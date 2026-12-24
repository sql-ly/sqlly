//! Static checks for Oracle SQL and PL/SQL that run while the user types.
//!
//! Each script is split into statements first ([`script_units`]), so a rule
//! only sees one statement or PL/SQL unit, never SQL*Plus lines, comments or
//! the inside of strings. A rule reports nothing when it cannot tell: a
//! statement still being typed, a name declared elsewhere, a keyword used as
//! a column. Every rule is one pass over the tokens.

use sqlly_lang::sqllex::oracle_script::{ScriptUnit, script_units};
use sqlly_lang::sqllex::{IdentQuote, Token, TokenKind};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OracleLintSeverity {
    Warning,
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum OracleLintRule {
    /// A `WHEN OTHERS` handler that drops the error.
    SwallowedException,
    /// `VARCHAR(n)` instead of `VARCHAR2(n)`.
    LegacyVarchar,
    /// `WHERE ROWNUM …` filters before the `ORDER BY` of the same query.
    RownumBeforeOrderBy,
    /// `FETCH … BULK COLLECT INTO` without `LIMIT`.
    BulkCollectWithoutLimit,
    /// `COMMIT` / `ROLLBACK` in a DML trigger (ORA-04092).
    TransactionControlInTrigger,
    /// `SELECT * INTO` something other than a `%ROWTYPE` record.
    SelectStarInto,
    /// `EXECUTE IMMEDIATE` with a value concatenated into the text.
    DynamicSqlConcatenation,
    /// `COUNT(*)` only to see whether a row exists.
    CountForExistence,
    /// `NOT IN (SELECT …)` that a NULL would empty.
    NotInSubquery,
    /// `COMMIT` on every pass of a loop.
    CommitInLoop,
    /// `TO_DATE(x)` without a format.
    ToDateWithoutFormat,
    /// `UPDATE` without `WHERE`.
    UpdateWithoutWhere,
    /// `DELETE` without `WHERE`.
    DeleteWithoutWhere,
    /// A `LONG` / `LONG RAW` column or variable.
    DeprecatedLong,
    /// `WM_CONCAT`.
    DeprecatedWmConcat,
    /// `SELECT … INTO` with no `NO_DATA_FOUND` handler in the unit.
    UnhandledNoDataFound,
    /// A function around the column a `WHERE` compares.
    FunctionOnFilteredColumn,
}

impl OracleLintRule {
    /// Stable id, the same in every language.
    pub fn code(self) -> &'static str {
        match self {
            Self::SwallowedException => "ORA-LINT-001",
            Self::LegacyVarchar => "ORA-LINT-002",
            Self::RownumBeforeOrderBy => "ORA-LINT-003",
            Self::BulkCollectWithoutLimit => "ORA-LINT-004",
            Self::TransactionControlInTrigger => "ORA-LINT-005",
            Self::SelectStarInto => "ORA-LINT-006",
            Self::DynamicSqlConcatenation => "ORA-LINT-007",
            Self::CountForExistence => "ORA-LINT-008",
            Self::NotInSubquery => "ORA-LINT-009",
            Self::CommitInLoop => "ORA-LINT-010",
            Self::ToDateWithoutFormat => "ORA-LINT-011",
            Self::UpdateWithoutWhere | Self::DeleteWithoutWhere => "ORA-LINT-012",
            Self::DeprecatedLong => "ORA-LINT-013",
            Self::DeprecatedWmConcat => "ORA-LINT-014",
            Self::UnhandledNoDataFound => "ORA-LINT-015",
            Self::FunctionOnFilteredColumn => "ORA-LINT-016",
        }
    }

    /// `Info` where the code may well be right and only its author can tell.
    pub fn severity(self) -> OracleLintSeverity {
        match self {
            Self::LegacyVarchar
            | Self::SelectStarInto
            | Self::CountForExistence
            | Self::NotInSubquery
            | Self::DeprecatedLong
            | Self::UnhandledNoDataFound
            | Self::FunctionOnFilteredColumn => OracleLintSeverity::Info,
            _ => OracleLintSeverity::Warning,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OracleLintDiagnostic {
    pub rule: OracleLintRule,
    /// The keyword or function the message names (`COMMIT`, `UPPER`).
    pub subject: Option<String>,
    pub start: usize,
    pub end: usize,
}

/// Check an Oracle script. Findings come back in source order.
pub fn lint_oracle_sql(sql: &str) -> Vec<OracleLintDiagnostic> {
    let mut out = Vec::new();
    for unit in script_units(sql) {
        let lint = UnitLint::new(&unit);
        // Wrapped source is an encoded blob.
        if lint.kind == UnitKind::Skipped {
            continue;
        }
        lint.blocks(&mut out);
        lint.queries(&mut out);
        lint.statements(&mut out);
        lint.words(&mut out);
    }
    out.sort_by_key(|d| (d.start, d.rule));
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnitKind {
    Sql,
    /// `CREATE TABLE`, `ALTER TABLE`, `CREATE TYPE`.
    TableDdl,
    PlSql,
    /// A trigger that fires on INSERT, UPDATE or DELETE.
    DmlTrigger,
    Skipped,
}

struct UnitLint<'a> {
    toks: &'a [Token<'a>],
    terminated: bool,
    kind: UnitKind,
    /// For each `(`, the index of its `)`.
    close: Vec<Option<usize>>,
}

const AGGREGATES: &[&str] = &[
    "COUNT",
    "SUM",
    "MIN",
    "MAX",
    "AVG",
    "LISTAGG",
    "MEDIAN",
    "STDDEV",
    "VARIANCE",
    "XMLAGG",
    "COLLECT",
    "JSON_ARRAYAGG",
    "JSON_OBJECTAGG",
];

fn finding(rule: OracleLintRule, from: &Token<'_>, to: &Token<'_>) -> OracleLintDiagnostic {
    OracleLintDiagnostic {
        rule,
        subject: None,
        start: from.span.start,
        end: to.span.end,
    }
}

impl<'a> UnitLint<'a> {
    fn new(unit: &'a ScriptUnit<'a>) -> Self {
        let toks = unit.tokens.as_slice();
        let mut close = vec![None; toks.len()];
        let mut open = Vec::new();
        for (i, t) in toks.iter().enumerate() {
            match t.kind {
                TokenKind::LParen => open.push(i),
                TokenKind::RParen => {
                    if let Some(o) = open.pop() {
                        close[o] = Some(i);
                    }
                }
                _ => {}
            }
        }
        let mut lint = Self {
            toks,
            terminated: unit.terminated,
            kind: UnitKind::Sql,
            close,
        };
        lint.kind = lint.classify(unit.plsql);
        lint
    }

    fn classify(&self, plsql: bool) -> UnitKind {
        let head = || 0..self.toks.len().min(12);
        if !plsql {
            let ddl = self.is(0, "CREATE") || self.is(0, "ALTER");
            let table = head().any(|i| self.is(i, "TABLE") || self.is(i, "TYPE"));
            return if ddl && table {
                UnitKind::TableDdl
            } else {
                UnitKind::Sql
            };
        }
        if !self.is(0, "CREATE") {
            return UnitKind::PlSql;
        }
        if head().any(|i| self.is(i, "WRAPPED")) {
            return UnitKind::Skipped;
        }
        let trigger = (0..self.toks.len().min(6)).any(|i| self.is(i, "TRIGGER"));
        let dml = (0..self.toks.len())
            .take_while(|&i| !["BEGIN", "DECLARE", "CALL"].iter().any(|w| self.is(i, w)))
            .any(|i| ["INSERT", "UPDATE", "DELETE"].iter().any(|w| self.is(i, w)));
        if trigger && dml {
            UnitKind::DmlTrigger
        } else {
            UnitKind::PlSql
        }
    }

    fn plsql(&self) -> bool {
        matches!(self.kind, UnitKind::PlSql | UnitKind::DmlTrigger)
    }

    fn word(&self, i: usize) -> Option<&'a str> {
        let t = self.toks.get(i)?;
        matches!(
            t.kind,
            TokenKind::Keyword | TokenKind::Ident(IdentQuote::None)
        )
        .then_some(t.text)
    }

    /// Whether token `i` is the keyword `word`: not quoted, not a member of
    /// something (`t.update`, `list.DELETE`) and not `$IF`-style conditional
    /// compilation.
    fn is(&self, i: usize, word: &str) -> bool {
        self.word(i).is_some_and(|w| w.eq_ignore_ascii_case(word))
            && !i.checked_sub(1).is_some_and(|p| {
                self.toks[p].kind == TokenKind::Dot
                    || (self.toks[p].text == "$"
                        && self.toks[p].span.end == self.toks[i].span.start)
            })
    }

    fn any(&self, i: usize, words: &[&str]) -> bool {
        words.iter().any(|w| self.is(i, w))
    }

    fn text(&self, i: usize) -> &'a str {
        self.toks.get(i).map_or("", |t| t.text)
    }

    fn kind_at(&self, i: usize) -> Option<TokenKind> {
        self.toks.get(i).map(|t| t.kind)
    }

    /// Whether a statement starts at `i`.
    fn starts_statement(&self, i: usize) -> bool {
        let Some(p) = i.checked_sub(1) else {
            return true;
        };
        self.toks[p].kind == TokenKind::Semicolon
            || self.text(p).ends_with(">>")
            || (self.plsql() && self.any(p, &["BEGIN", "THEN", "ELSE", "LOOP"]))
    }

    /// Checks that depend on the enclosing block or loop.
    fn blocks(&self, out: &mut Vec<OracleLintDiagnostic>) {
        if !self.plsql() {
            return;
        }
        #[derive(PartialEq)]
        enum Kind {
            Block,
            Case,
            If,
            Loop,
        }
        struct Frame {
            kind: Kind,
            /// `WHEN OTHERS THEN` and whether the handler reports the error.
            handler: Option<(usize, bool)>,
            commits: Vec<usize>,
            batched: bool,
        }
        let autonomous = (0..self.toks.len()).any(|i| self.is(i, "AUTONOMOUS_TRANSACTION"));
        let mut stack: Vec<Frame> = Vec::new();
        let mut close = |stack: &mut Vec<Frame>, kinds: &[Kind]| {
            // A closer with no opener belongs to something not tracked, such
            // as the END of a package.
            if !stack.iter().any(|f| kinds.contains(&f.kind)) {
                return;
            }
            while let Some(frame) = stack.pop() {
                let done = kinds.contains(&frame.kind);
                if done {
                    match frame.handler {
                        Some((at, false)) => out.push(finding(
                            OracleLintRule::SwallowedException,
                            &self.toks[at],
                            &self.toks[at + 1],
                        )),
                        Some((_, true)) => mark_reported(stack),
                        None => {}
                    }
                    if frame.kind == Kind::Loop {
                        if frame.batched {
                            if let Some(outer) = stack.iter_mut().rfind(|f| f.kind == Kind::Loop) {
                                outer.batched = true;
                            }
                        } else {
                            out.extend(frame.commits.iter().map(|&at| {
                                finding(
                                    OracleLintRule::CommitInLoop,
                                    &self.toks[at],
                                    &self.toks[at],
                                )
                            }));
                        }
                    }
                    return;
                }
            }
        };
        fn mark_reported(stack: &mut [Frame]) {
            if let Some((_, reported)) = stack.iter_mut().rev().find_map(|f| f.handler.as_mut()) {
                *reported = true;
            }
        }
        let push = |stack: &mut Vec<Frame>, kind| {
            stack.push(Frame {
                kind,
                handler: None,
                commits: Vec::new(),
                batched: false,
            });
        };
        let mut transaction_control = Vec::new();
        let mut i = 0;
        while i < self.toks.len() {
            let Some(word) = self.word(i) else {
                i += 1;
                continue;
            };
            // Whatever writes the error down, by name: `log_error(1)`,
            // `DBMS_OUTPUT.PUT_LINE('Failed')`, `SQLERRM`.
            let upper = word.to_ascii_uppercase();
            if ["LOG", "ERR", "PUT_LINE"].iter().any(|w| upper.contains(w)) {
                mark_reported(&mut stack);
            }
            match upper.as_str() {
                _ if !self.is(i, word) => {}
                "BEGIN" => push(&mut stack, Kind::Block),
                "CASE" => push(&mut stack, Kind::Case),
                "IF" if self.starts_statement(i) => push(&mut stack, Kind::If),
                "LOOP" => push(&mut stack, Kind::Loop),
                "END" => {
                    let (kinds, len): (&[Kind], usize) = if self.is(i + 1, "IF") {
                        (&[Kind::If], 2)
                    } else if self.is(i + 1, "LOOP") {
                        (&[Kind::Loop], 2)
                    } else if self.is(i + 1, "CASE") {
                        (&[Kind::Case], 2)
                    } else {
                        (&[Kind::Block, Kind::Case], 1)
                    };
                    close(&mut stack, kinds);
                    i += len;
                    continue;
                }
                "WHEN" if self.is(i + 1, "OTHERS") && self.is(i + 2, "THEN") => {
                    if let Some(top) = stack.last_mut()
                        && top.kind == Kind::Block
                    {
                        top.handler = Some((i, false));
                    }
                }
                "RAISE" | "SQLCODE" => mark_reported(&mut stack),
                "ROWNUM" | "LIMIT" | "FORALL" | "FIRST" => {
                    if let Some(l) = stack.iter_mut().rfind(|f| f.kind == Kind::Loop) {
                        l.batched = true;
                    }
                }
                "COMMIT" | "ROLLBACK" if self.starts_statement(i) => {
                    transaction_control.push(i);
                    // Under an IF it is a batch commit, which is the advice.
                    if word.eq_ignore_ascii_case("COMMIT")
                        && let Some(at) = stack.iter().rposition(|f| f.kind == Kind::Loop)
                        && stack[at..]
                            .iter()
                            .all(|f| matches!(f.kind, Kind::Loop | Kind::Block))
                    {
                        stack[at].commits.push(i);
                    }
                }
                _ => {}
            }
            // `DBMS_SESSION.SLEEP`: a loop that waits, not one that races.
            if word.eq_ignore_ascii_case("SLEEP")
                && let Some(l) = stack.iter_mut().rfind(|f| f.kind == Kind::Loop)
            {
                l.batched = true;
            }
            i += 1;
        }
        if self.kind == UnitKind::DmlTrigger && !autonomous {
            out.extend(
                transaction_control
                    .into_iter()
                    .map(|at| OracleLintDiagnostic {
                        subject: Some(self.text(at).to_ascii_uppercase()),
                        ..finding(
                            OracleLintRule::TransactionControlInTrigger,
                            &self.toks[at],
                            &self.toks[at],
                        )
                    }),
            );
        }
    }

    /// Checks that depend on which query and clause a token is in.
    fn queries(&self, out: &mut Vec<OracleLintDiagnostic>) {
        #[derive(Default, Clone, Copy, PartialEq)]
        enum Clause {
            #[default]
            None,
            List,
            From,
            Where,
            Tail,
        }
        #[derive(Default)]
        struct Query {
            select: Option<usize>,
            clause: Clause,
            rownum: Option<usize>,
            ordered: bool,
            /// Reads an already sorted subquery, or joins a UNION.
            exempt: bool,
            aggregate: bool,
            grouped: bool,
            dual: bool,
            into: Option<usize>,
        }
        let handled = !self.plsql()
            || (0..self.toks.len()).any(|i| self.any(i, &["NO_DATA_FOUND", "OTHERS"]));
        let finish = |q: &Query, complete: bool, out: &mut Vec<OracleLintDiagnostic>| {
            if let Some(at) = q.rownum
                && q.select.is_some()
                && q.ordered
                && !q.exempt
            {
                out.push(finding(
                    OracleLintRule::RownumBeforeOrderBy,
                    &self.toks[at],
                    &self.toks[at],
                ));
            }
            if let (Some(select), Some(into)) = (q.select, q.into)
                && complete
                && !handled
                && !q.dual
                && (!q.aggregate || q.grouped)
            {
                out.push(finding(
                    OracleLintRule::UnhandledNoDataFound,
                    &self.toks[select],
                    &self.toks[into],
                ));
            }
        };
        let mut stack = vec![Query::default()];
        for i in 0..self.toks.len() {
            let depth = stack.len();
            let q = stack.last_mut().expect("the outermost query stays");
            match self.toks[i].kind {
                TokenKind::LParen => {
                    stack.push(Query::default());
                    continue;
                }
                TokenKind::RParen => {
                    if depth > 1 {
                        let inner = stack.pop().expect("depth checked");
                        finish(&inner, true, out);
                        let outer = stack.last_mut().expect("depth checked");
                        if inner.select.is_some() {
                            outer.exempt |= inner.ordered && outer.clause == Clause::From;
                        } else {
                            // Grouping parentheses or a function call.
                            if outer.clause == Clause::Where || outer.select.is_none() {
                                outer.rownum = outer.rownum.or(inner.rownum);
                            }
                            outer.aggregate |= inner.aggregate;
                        }
                    }
                    continue;
                }
                TokenKind::Semicolon => {
                    for q in stack.drain(..) {
                        finish(&q, true, out);
                    }
                    stack.push(Query::default());
                    continue;
                }
                _ => {}
            }
            let Some(word) = self.word(i) else { continue };
            if !self.is(i, word) {
                continue;
            }
            match word.to_ascii_uppercase().as_str() {
                "SELECT" => {
                    if q.select.is_none() {
                        q.select = Some(i);
                    }
                    q.clause = Clause::List;
                }
                "UNION" | "MINUS" | "INTERSECT" | "EXCEPT" => q.exempt = true,
                "FROM" if q.clause == Clause::List => {
                    q.clause = Clause::From;
                    q.dual = self.is(i + 1, "DUAL");
                }
                "INTO"
                    if q.clause == Clause::List
                        && !i.checked_sub(1).is_some_and(|p| self.is(p, "COLLECT")) =>
                {
                    q.into = Some(i);
                }
                "WHERE" => q.clause = Clause::Where,
                "GROUP" if self.is(i + 1, "BY") => {
                    q.grouped = true;
                    q.clause = Clause::Tail;
                }
                "ORDER" if self.is(i + 1, "BY") => {
                    q.clause = Clause::Tail;
                    q.ordered = true;
                    q.exempt |= self.is(i + 2, "ROWNUM");
                }
                "HAVING" | "CONNECT" | "START" | "RETURNING" | "FETCH" | "SET" => {
                    q.clause = Clause::Tail;
                }
                "ROWNUM" => {
                    if q.rownum.is_none() && (q.clause == Clause::Where || q.select.is_none()) {
                        q.rownum = Some(i);
                    }
                }
                w if q.clause != Clause::Where => {
                    // `COUNT(*) OVER (…)` returns every row.
                    q.aggregate |= AGGREGATES.contains(&w)
                        && self.kind_at(i + 1) == Some(TokenKind::LParen)
                        && self.close[i + 1].is_some_and(|c| !self.is(c + 1, "OVER"));
                }
                w @ ("UPPER" | "LOWER" | "TRUNC" | "NVL") => {
                    if let Some(end) = self.wraps_compared_column(i) {
                        out.push(OracleLintDiagnostic {
                            subject: Some(w.to_string()),
                            ..finding(
                                OracleLintRule::FunctionOnFilteredColumn,
                                &self.toks[i],
                                &self.toks[end],
                            )
                        });
                    }
                }
                _ => {}
            }
        }
        for q in stack {
            finish(&q, false, out);
        }
    }

    /// For `UPPER(col) = …` in a WHERE, the index of its `)`.
    fn wraps_compared_column(&self, i: usize) -> Option<usize> {
        let prev = i.checked_sub(1)?;
        if !(self.any(prev, &["WHERE", "AND", "OR", "NOT"])
            || self.kind_at(prev) == Some(TokenKind::LParen))
        {
            return None;
        }
        let end = (*self.close.get(i + 1)?)?;
        let mut at = i + 2;
        let name = |at: usize| {
            matches!(
                self.kind_at(at),
                Some(TokenKind::Ident(_) | TokenKind::Keyword)
            )
        };
        if !name(at) || self.any(at, &["SYSDATE", "SYSTIMESTAMP", "USER", "NULL", "ROWNUM"]) {
            return None;
        }
        while self.kind_at(at + 1) == Some(TokenKind::Dot) && name(at + 2) {
            at += 2;
        }
        if !matches!(
            self.kind_at(at + 1),
            Some(TokenKind::RParen | TokenKind::Comma)
        ) {
            return None;
        }
        // Parameters and variables by their usual prefixes.
        let lower = self.text(at).to_ascii_lowercase();
        if self.plsql()
            && ["p_", "v_", "l_", "g_"]
                .iter()
                .any(|p| lower.starts_with(p))
        {
            return None;
        }
        let compared = matches!(self.text(end + 1), "=" | "<" | ">" | "<=" | ">=")
            || self.any(end + 1, &["LIKE", "IN", "BETWEEN"]);
        compared.then_some(end)
    }

    /// Checks on one statement from its first word to its `;`.
    fn statements(&self, out: &mut Vec<OracleLintDiagnostic>) {
        // Names seen so far, and those declared `%ROWTYPE`.
        let mut seen: HashSet<String> = HashSet::new();
        let mut row_records: HashSet<String> = HashSet::new();
        let mut start = 0;
        while start < self.toks.len() {
            // Up to the `;`, or to the next word that starts a statement.
            let mut end = start + 1;
            while end < self.toks.len() && !self.starts_statement(end) {
                end += 1;
            }
            let ended = self.toks[end - 1].kind == TokenKind::Semicolon
                || (end == self.toks.len() && !self.plsql() && self.terminated);
            for i in start..end {
                if self.is(i, "ROWTYPE") && self.text(i.wrapping_sub(1)) == "%" {
                    row_records.extend(self.rowtype_owner(i - 1).map(str::to_ascii_lowercase));
                }
                if let Some(word) = self.word(i) {
                    if word.eq_ignore_ascii_case("SELECT")
                        && self.text(i + 1) == "*"
                        && self.is(i + 2, "INTO")
                        && let Some(target) = self.word(i + 3)
                    {
                        let target = target.to_ascii_lowercase();
                        let single = self.is(i + 4, "FROM");
                        let list = self.kind_at(i + 4) == Some(TokenKind::Comma);
                        if list
                            || (single && seen.contains(&target) && !row_records.contains(&target))
                        {
                            out.push(finding(
                                OracleLintRule::SelectStarInto,
                                &self.toks[i],
                                &self.toks[i + 2],
                            ));
                        }
                    }
                    seen.insert(word.to_ascii_lowercase());
                }
            }
            if ended {
                self.ended_statement(start, end, out);
            }
            start = end;
        }
        self.counts(out);
    }

    /// The name in `name [IN] [OUT] [NOCOPY] a.b%ROWTYPE`, from its `%`.
    fn rowtype_owner(&self, percent: usize) -> Option<&'a str> {
        let mut at = percent.checked_sub(1)?;
        while at >= 2 && self.toks[at - 1].kind == TokenKind::Dot {
            at -= 2;
        }
        at = at.checked_sub(1)?;
        while self.any(at, &["IN", "OUT", "NOCOPY", "CONSTANT"]) {
            at = at.checked_sub(1)?;
        }
        self.word(at)
    }

    fn ended_statement(&self, start: usize, end: usize, out: &mut Vec<OracleLintDiagnostic>) {
        let first = &self.toks[start];
        if self.is(start, "FETCH") && self.plsql() {
            let bulk = (start..end).find(|&i| {
                self.is(i, "BULK") && self.is(i + 1, "COLLECT") && self.is(i + 2, "INTO")
            });
            if let Some(at) = bulk
                && !(at..end).any(|i| self.is(i, "LIMIT"))
            {
                out.push(finding(
                    OracleLintRule::BulkCollectWithoutLimit,
                    &self.toks[at],
                    &self.toks[at + 2],
                ));
            }
        } else if self.is(start, "EXECUTE") && self.is(start + 1, "IMMEDIATE") {
            if self.concatenates_a_value(start + 2, end) {
                out.push(finding(
                    OracleLintRule::DynamicSqlConcatenation,
                    first,
                    &self.toks[start + 1],
                ));
            }
        } else if self.any(start, &["UPDATE", "DELETE"]) {
            let update = self.is(start, "UPDATE");
            // `MERGE … THEN UPDATE SET` filters in its ON; an inline view
            // filters inside its parentheses.
            let target = if self.is(start + 1, "FROM") {
                start + 2
            } else {
                start + 1
            };
            if self.is(target, "SET") || self.word(target).is_none() && !self.quoted(target) {
                return;
            }
            let mut depth = 0usize;
            let mut set = false;
            for i in start..end {
                match self.toks[i].kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => depth = depth.saturating_sub(1),
                    _ if depth == 0 && self.is(i, "WHERE") => return,
                    _ if depth == 0 && self.is(i, "SET") => set = true,
                    _ => {}
                }
            }
            if update && !set {
                return;
            }
            let rule = if update {
                OracleLintRule::UpdateWithoutWhere
            } else {
                OracleLintRule::DeleteWithoutWhere
            };
            out.push(finding(rule, first, first));
        }
    }

    fn quoted(&self, i: usize) -> bool {
        matches!(self.kind_at(i), Some(TokenKind::Ident(_)))
    }

    /// Whether the text of an `EXECUTE IMMEDIATE` is built by appending to a
    /// literal that has just opened a value (`… id = ' || v`). Table and
    /// column names cannot be bound, so `'TRUNCATE TABLE ' || t` is fine.
    fn concatenates_a_value(&self, from: usize, end: usize) -> bool {
        let literal = |i: usize| {
            self.toks
                .get(i)
                .filter(|t| matches!(t.kind, TokenKind::StringLit(_)))
                .map(|t| t.text)
        };
        let Some(first) = literal(from) else {
            return false;
        };
        let head = first
            .trim_start_matches(|c: char| !c.is_alphabetic())
            .to_ascii_uppercase();
        if ![
            "SELECT", "INSERT", "UPDATE", "DELETE", "MERGE", "WITH", "BEGIN", "DECLARE", "CALL",
        ]
        .iter()
        .any(|w| head.starts_with(w))
            || (from..end).any(|i| self.is(i, "USING"))
        {
            return false;
        }
        (from..end).any(|i| {
            let Some(text) = literal(i) else {
                return false;
            };
            let body = text[..text.len() - 1].trim_end();
            let upper = body
                .get(body.len().saturating_sub(12)..)
                .unwrap_or("")
                .to_ascii_uppercase();
            let opens_value = body.ends_with(['=', '<', '>', '\''])
                || [" LIKE", " IN (", " IN(", "VALUES (", "VALUES("]
                    .iter()
                    .any(|s| upper.ends_with(s));
            opens_value
                && self.text(i + 1) == "||"
                && self.word(i + 2).is_some_and(|w| {
                    !["DBMS_ASSERT", "CHR", "TO_CHAR", "SYSDATE"]
                        .iter()
                        .any(|s| s.eq_ignore_ascii_case(w))
                })
        })
    }

    /// `SELECT COUNT(*) INTO n …; IF n > 0` where `n` serves nothing else.
    fn counts(&self, out: &mut Vec<OracleLintDiagnostic>) {
        const WINDOW: usize = 200;
        for i in 0..self.toks.len() {
            if !(self.is(i, "SELECT")
                && self.is(i + 1, "COUNT")
                && self.kind_at(i + 2) == Some(TokenKind::LParen)
                && matches!(self.text(i + 3), "*" | "1")
                && self.kind_at(i + 4) == Some(TokenKind::RParen)
                && self.is(i + 5, "INTO"))
            {
                continue;
            }
            let Some(name) = self.word(i + 6) else {
                continue;
            };
            let window = i + 7..self.toks.len().min(i + WINDOW);
            let mut checks = 0;
            let mut other = false;
            let mut in_query = true;
            for j in window {
                in_query &= self.toks[j].kind != TokenKind::Semicolon;
                if in_query {
                    // Already stops at the first row, or counts groups.
                    other |= self.any(j, &["ROWNUM", "FETCH", "GROUP"]);
                } else if self.is(j, name) {
                    let zero = matches!(self.text(j + 1), ">" | "=" | "!=" | "<>")
                        && self.text(j + 2) == "0";
                    if zero {
                        checks += 1;
                    } else {
                        // Counted again: a new use of the variable.
                        if j > 0 && self.is(j - 1, "INTO") {
                            break;
                        }
                        other = true;
                    }
                }
            }
            if checks > 0 && !other {
                out.push(finding(
                    OracleLintRule::CountForExistence,
                    &self.toks[i + 1],
                    &self.toks[i + 4],
                ));
            }
        }
    }

    /// Checks on a word and its neighbours.
    fn words(&self, out: &mut Vec<OracleLintDiagnostic>) {
        // The next `IS NOT NULL` at or after each token.
        let mut next_not_null = vec![usize::MAX; self.toks.len() + 1];
        for i in (0..self.toks.len()).rev() {
            let here = self.is(i, "IS") && self.is(i + 1, "NOT") && self.is(i + 2, "NULL");
            next_not_null[i] = if here { i } else { next_not_null[i + 1] };
        }
        // Columns by position: a call's own commas, not those of nested ones.
        let mut has_comma: HashMap<usize, bool> = HashMap::new();
        let mut open = Vec::new();
        for (i, t) in self.toks.iter().enumerate() {
            match t.kind {
                TokenKind::LParen => open.push(i),
                TokenKind::RParen => {
                    open.pop();
                }
                TokenKind::Comma => {
                    if let Some(&o) = open.last() {
                        has_comma.insert(o, true);
                    }
                }
                _ => {}
            }
        }
        for (i, t) in self.toks.iter().enumerate() {
            let Some(word) = self.word(i) else { continue };
            let calls = self.kind_at(i + 1) == Some(TokenKind::LParen);
            match word.to_ascii_uppercase().as_str() {
                "WM_CONCAT"
                    if calls
                        && (self.is(i, word)
                            || i >= 2 && self.text(i - 2).eq_ignore_ascii_case("WMSYS")) =>
                {
                    out.push(finding(OracleLintRule::DeprecatedWmConcat, t, t));
                }
                _ if !self.is(i, word) => {}
                "VARCHAR" if calls => out.push(finding(OracleLintRule::LegacyVarchar, t, t)),
                "NOT" if self.is(i + 1, "IN") && self.is(i + 3, "SELECT") => {
                    if let Some(Some(end)) = self.close.get(i + 2)
                        && next_not_null[i + 3] > *end
                    {
                        out.push(finding(OracleLintRule::NotInSubquery, t, &self.toks[i + 1]));
                    }
                }
                "TO_DATE" if calls => {
                    if let Some(end) = self.close[i + 1]
                        && end > i + 2
                        && !self.is(i + 2, "NULL")
                        && !has_comma.contains_key(&(i + 1))
                    {
                        out.push(finding(
                            OracleLintRule::ToDateWithoutFormat,
                            t,
                            &self.toks[end],
                        ));
                    }
                }
                "LONG" if self.kind != UnitKind::Sql => {
                    let named = i
                        .checked_sub(1)
                        .is_some_and(|p| self.word(p).is_some() || self.quoted(p));
                    let typed = matches!(
                        self.kind_at(i + 1),
                        Some(TokenKind::Comma | TokenKind::RParen | TokenKind::Semicolon)
                    ) || self.text(i + 1) == ":="
                        || self.any(i + 1, &["RAW", "NOT", "NULL", "DEFAULT", "IS", "AS"]);
                    if named && typed {
                        out.push(finding(OracleLintRule::DeprecatedLong, t, t));
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(sql: &str) -> Vec<&'static str> {
        lint_oracle_sql(sql).iter().map(|d| d.rule.code()).collect()
    }

    #[track_caller]
    fn flags(code: &str, sql: &str) {
        assert!(codes(sql).contains(&code), "{code} missing: {sql}");
    }

    #[track_caller]
    fn quiet(code: &str, sql: &str) {
        assert!(!codes(sql).contains(&code), "{code} misfires: {sql}");
    }

    #[track_caller]
    fn clean(sql: &str) {
        assert_eq!(codes(sql), Vec::<&str>::new(), "{sql}");
    }

    #[test]
    fn when_others_that_drops_the_error() {
        let c = "ORA-LINT-001";
        flags(c, "BEGIN p; EXCEPTION WHEN OTHERS THEN NULL; END;");
        flags(
            c,
            "BEGIN p; EXCEPTION WHEN OTHERS THEN IF x THEN y; END IF; BEGIN z; END; END;\n/",
        );
        // The inner handler drops it, the outer one does not.
        let nested = "BEGIN p; EXCEPTION WHEN OTHERS THEN BEGIN q; EXCEPTION WHEN OTHERS THEN NULL; END; RAISE; END;";
        assert_eq!(codes(nested), [c]);
        for ok in [
            "BEGIN p; EXCEPTION WHEN OTHERS THEN RAISE; END;",
            "BEGIN p; EXCEPTION WHEN OTHERS THEN IF a THEN b; END IF; BEGIN q; END; RAISE; END;",
            "BEGIN p; EXCEPTION WHEN OTHERS THEN x := CASE WHEN a THEN 1 END; ROLLBACK; RAISE_APPLICATION_ERROR(-20001, 'x'); END;",
            "BEGIN p; EXCEPTION WHEN OTHERS THEN FOR i IN 1..2 LOOP EXIT WHEN i = 1; END LOOP; RAISE; END;",
            "BEGIN p; EXCEPTION WHEN OTHERS THEN log_it(SQLERRM); END;",
            "BEGIN p; EXCEPTION WHEN OTHERS THEN log_it(DBMS_UTILITY.FORMAT_ERROR_STACK); END;",
            "BEGIN p; EXCEPTION WHEN OTHERS THEN dbms_output.put_line('Failed'); END;",
            // Still being typed.
            "BEGIN p; EXCEPTION WHEN OTHERS THEN ",
            // Not a handler.
            "SELECT CASE WHEN others THEN 1 END FROM t;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn varchar_type() {
        flags("ORA-LINT-002", "CREATE TABLE t (a VARCHAR(10));");
        flags("ORA-LINT-002", "DECLARE v VARCHAR(20); BEGIN NULL; END;");
        clean("CREATE TABLE t (a VARCHAR2(10), \"VARCHAR\" NUMBER);");
        clean("SELECT varchar, 'VARCHAR(10)' FROM t -- VARCHAR(10)\n;");
    }

    #[test]
    fn rownum_with_order_by() {
        let c = "ORA-LINT-003";
        flags(c, "SELECT * FROM emp WHERE ROWNUM <= 10 ORDER BY sal DESC;");
        flags(
            c,
            "SELECT * FROM emp WHERE a = 1 AND (ROWNUM <= 10) ORDER BY sal",
        );
        flags(
            c,
            "SELECT * FROM (SELECT * FROM emp WHERE ROWNUM < 5 ORDER BY sal) x;",
        );
        for ok in [
            "SELECT * FROM (SELECT * FROM emp ORDER BY sal DESC) WHERE ROWNUM <= 10;",
            "SELECT * FROM (SELECT * FROM emp ORDER BY sal DESC) WHERE ROWNUM <= 10 ORDER BY sal;",
            "SELECT ROWNUM, x.* FROM emp x ORDER BY sal;",
            "SELECT * FROM emp WHERE ROWNUM <= 10 ORDER BY ROWNUM;",
            "SELECT a FROM t WHERE ROWNUM < 2 UNION ALL SELECT b FROM u ORDER BY 1;",
            "SELECT LISTAGG(a, ',') WITHIN GROUP (ORDER BY a) FROM t WHERE ROWNUM < 5;",
            "SELECT a FROM t WHERE ROWNUM < 5;\nSELECT b FROM u ORDER BY b;",
            "SELECT a FROM t WHERE ROWNUM < 5\n/\nSELECT b FROM u ORDER BY b\n/\n",
            "SELECT a, ROW_NUMBER() OVER (ORDER BY b) FROM t WHERE ROWNUM < 5;",
            "SELECT t.rownum FROM t WHERE t.\"ROWNUM\" = 1 ORDER BY a;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn bulk_collect() {
        let c = "ORA-LINT-004";
        flags(c, "BEGIN FETCH c BULK COLLECT INTO l_rows; END;");
        for ok in [
            "BEGIN FETCH c BULK COLLECT INTO l_rows LIMIT 500; END;",
            // LIMIT does not exist on these.
            "BEGIN SELECT id BULK COLLECT INTO l_ids FROM dept; END;",
            "BEGIN DELETE FROM t WHERE a = 1 RETURNING id BULK COLLECT INTO l_ids; END;",
            "BEGIN FETCH c BULK COLLECT INTO l_rows",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn transaction_control_in_triggers() {
        let c = "ORA-LINT-005";
        let sql = "CREATE OR REPLACE EDITIONABLE TRIGGER t BEFORE INSERT OR UPDATE ON emp FOR EACH ROW BEGIN COMMIT; END;";
        flags(c, sql);
        assert_eq!(lint_oracle_sql(sql)[0].subject.as_deref(), Some("COMMIT"));
        for ok in [
            "CREATE OR REPLACE TRIGGER t BEFORE INSERT ON emp FOR EACH ROW DECLARE PRAGMA AUTONOMOUS_TRANSACTION; BEGIN COMMIT; END;",
            "CREATE OR REPLACE TRIGGER t AFTER LOGON ON DATABASE BEGIN COMMIT; END;",
            "CREATE OR REPLACE TRIGGER t BEFORE UPDATE OF a ON emp BEGIN NULL; END;\n/\nCOMMIT;\n",
            "CREATE PROCEDURE trigger_it AS BEGIN DELETE FROM t WHERE a = 1; COMMIT; END;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn select_star_into() {
        let c = "ORA-LINT-006";
        flags(
            c,
            "DECLARE v NUMBER; BEGIN SELECT * INTO v FROM t WHERE a = 1; END;",
        );
        flags(c, "BEGIN SELECT * INTO a, b FROM t WHERE a = 1; END;");
        for ok in [
            "DECLARE r emp%ROWTYPE; BEGIN SELECT * INTO r FROM emp WHERE id = 1; END;",
            "DECLARE r hr.emp%ROWTYPE; BEGIN SELECT * INTO r FROM emp WHERE id = 1; END;",
            "CREATE PROCEDURE p(r IN OUT NOCOPY emp%ROWTYPE) IS BEGIN SELECT * INTO r FROM emp; END;",
            "BEGIN SELECT * INTO pkg.rec FROM emp; SELECT * INTO g_rec FROM emp; END;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn dynamic_sql() {
        let c = "ORA-LINT-007";
        flags(
            c,
            "BEGIN EXECUTE IMMEDIATE 'DELETE FROM emp WHERE id = ' || v_id; END;",
        );
        flags(
            c,
            "BEGIN EXECUTE IMMEDIATE 'SELECT 1 FROM t WHERE n = ''' || v_n || '''' INTO x; END;",
        );
        for ok in [
            "BEGIN EXECUTE IMMEDIATE 'DELETE FROM emp WHERE id = :1' USING v_id; END;",
            "BEGIN EXECUTE IMMEDIATE 'TRUNCATE TABLE ' || v_table; END;",
            "BEGIN EXECUTE IMMEDIATE 'ALTER SESSION SET x = ' || v; END;",
            "BEGIN EXECUTE IMMEDIATE 'SELECT COUNT(*) FROM ' || v_table INTO n; END;",
            "BEGIN EXECUTE IMMEDIATE 'DELETE FROM ' || t || ' WHERE id = :1' USING v_id; END;",
            "BEGIN EXECUTE IMMEDIATE 'SELECT 1 ' || 'FROM dual' INTO n; END;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn count_for_existence() {
        let c = "ORA-LINT-008";
        flags(
            c,
            "BEGIN SELECT COUNT(*) INTO n FROM emp WHERE d = 1; IF n > 0 THEN p; END IF; END;",
        );
        for ok in [
            "BEGIN SELECT COUNT(*) INTO n FROM emp; IF n > 0 THEN put_line(n); END IF; END;",
            "BEGIN SELECT COUNT(*) INTO n FROM emp WHERE ROWNUM = 1; IF n = 0 THEN p; END IF; END;",
            "BEGIN SELECT COUNT(*) INTO n FROM emp; IF n > 5 THEN p; END IF; END;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn not_in_subquery() {
        let c = "ORA-LINT-009";
        flags(c, "SELECT * FROM emp WHERE d NOT IN (SELECT id FROM dept);");
        quiet(
            c,
            "SELECT * FROM emp WHERE d NOT IN (SELECT id FROM dept WHERE id IS NOT NULL);",
        );
        quiet(c, "SELECT * FROM emp WHERE d NOT IN (1, 2);");
        quiet(c, "SELECT * FROM emp WHERE d NOT IN (SELECT id FROM");
    }

    #[test]
    fn commit_in_loop() {
        let c = "ORA-LINT-010";
        flags(
            c,
            "BEGIN FOR r IN (SELECT 1 FROM dual) LOOP p(r); COMMIT; END LOOP; END;",
        );
        for ok in [
            "BEGIN FOR r IN c LOOP p(r); IF MOD(i, 1000) = 0 THEN COMMIT; END IF; END LOOP; COMMIT; END;",
            "BEGIN LOOP DELETE FROM t WHERE ROWNUM <= 1000; EXIT WHEN SQL%ROWCOUNT = 0; COMMIT; END LOOP; END;",
            "BEGIN LOOP FETCH c BULK COLLECT INTO x LIMIT 100; COMMIT; END LOOP; END;",
            "BEGIN LOOP p; COMMIT; DBMS_SESSION.SLEEP(5); END LOOP; END;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn to_date() {
        let c = "ORA-LINT-011";
        flags(c, "SELECT TO_DATE('2026-01-01') FROM dual;");
        flags(c, "SELECT TO_DATE(f(a, b)) FROM t;");
        for ok in [
            "SELECT TO_DATE('2026-01-01', 'YYYY-MM-DD') FROM dual;",
            "SELECT TO_DATE('2026-01-0",
            "SELECT TO_DATE('2026-01-01' FROM dual;",
            "SELECT TO_DATE() FROM dual;",
            "SELECT TO_DATE(NULL) FROM dual;",
            "SELECT util.to_date(x) FROM t;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn dml_without_where() {
        let c = "ORA-LINT-012";
        for bad in [
            "UPDATE emp SET sal = 0;",
            "DELETE FROM emp;",
            "DELETE hr.\"Emp\";",
            "DELETE FROM emp\n/\n",
            "BEGIN IF x THEN UPDATE emp SET sal = 0; END IF; END;",
            "UPDATE emp SET sal = (SELECT s FROM b WHERE b.id = emp.id);",
        ] {
            flags(c, bad);
        }
        for ok in [
            "UPDATE emp SET sal = 0 WHERE id = 1;",
            "SELECT * FROM emp WHERE id = 1 FOR UPDATE;",
            "SELECT * FROM emp FOR UPDATE OF sal NOWAIT;",
            "MERGE INTO t USING s ON (t.id = s.id) WHEN MATCHED THEN UPDATE SET t.a = s.a DELETE WHERE t.a = 0 WHEN NOT MATCHED THEN INSERT (id) VALUES (s.id);",
            "BEGIN MERGE INTO t USING s ON (t.id = s.id) WHEN MATCHED THEN UPDATE SET t.a = s.a; END;",
            "CREATE TABLE c (p NUMBER REFERENCES q (id) ON DELETE CASCADE);",
            "CREATE TRIGGER g BEFORE INSERT OR UPDATE OR DELETE ON t BEGIN IF UPDATING THEN NULL; END IF; END;",
            "CREATE TRIGGER g AFTER UPDATE OR DELETE ON t BEGIN NULL; END;",
            "GRANT SELECT, UPDATE, DELETE ON t TO u;",
            "GRANT UPDATE ON t TO u;",
            "BEGIN l_tab.DELETE; l_tab.DELETE(1); END;",
            "UPDATE (SELECT a FROM t WHERE b = 1) SET a = 2;",
            "SELECT \"DELETE\", t.update FROM t;",
            "PROMPT delete everything\nSELECT 1 FROM dual;",
            // Still being typed.
            "UPDATE emp",
            "UPDATE emp SET sal = 0",
            "DELETE FROM emp",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn long_and_wm_concat() {
        flags("ORA-LINT-013", "CREATE TABLE t (id NUMBER, body LONG);");
        flags("ORA-LINT-013", "CREATE TABLE t (body LONG RAW NOT NULL);");
        flags("ORA-LINT-013", "DECLARE v LONG; BEGIN NULL; END;");
        quiet("ORA-LINT-013", "SELECT t.long, a AS \"LONG\" FROM t;");
        quiet("ORA-LINT-013", "SET LONG 20000\nSELECT a long, b FROM t;");
        flags("ORA-LINT-014", "SELECT WM_CONCAT(x) FROM t;");
        flags("ORA-LINT-014", "SELECT wmsys.wm_concat(x) FROM t;");
        quiet("ORA-LINT-014", "SELECT object_name wm_concat FROM t;");
    }

    #[test]
    fn unhandled_no_data_found() {
        let c = "ORA-LINT-015";
        flags(c, "BEGIN SELECT a INTO v FROM t WHERE id = 1; END;");
        flags(
            c,
            "BEGIN SELECT d, MAX(a) INTO x, y FROM t WHERE d = 1 GROUP BY d; END;",
        );
        for ok in [
            "BEGIN SELECT a INTO v FROM t WHERE id = 1; EXCEPTION WHEN NO_DATA_FOUND THEN v := 0; END;",
            "BEGIN SELECT COUNT(*) INTO v FROM t; SELECT NVL(MAX(a), 0) INTO v FROM t; END;",
            "BEGIN SELECT SYSDATE INTO v FROM dual; END;",
            "BEGIN SELECT a BULK COLLECT INTO v FROM t; END;",
            "BEGIN INSERT INTO t SELECT a FROM u; END;",
            "BEGIN SELECT a INTO v FROM t",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn function_on_filtered_column() {
        let c = "ORA-LINT-016";
        flags(c, "SELECT a FROM t WHERE UPPER(name) = 'A';");
        flags(c, "SELECT a FROM t WHERE x = 1 AND TRUNC(t.created) >= :d;");
        for ok in [
            "SELECT a FROM t WHERE name = UPPER(:p);",
            "SELECT a FROM t WHERE name = UPPER(other);",
            "SELECT a FROM t WHERE created >= TRUNC(SYSDATE);",
            "SELECT a FROM t WHERE created BETWEEN TRUNC(d1) AND TRUNC(d2);",
            "SELECT UPPER(name) FROM t WHERE a = 1 GROUP BY UPPER(name) ORDER BY UPPER(name);",
            "BEGIN UPDATE t SET a = 1 WHERE UPPER(p_name) = 'X'; END;",
        ] {
            quiet(c, ok);
        }
    }

    #[test]
    fn strings_quotes_comments_and_quoted_names_are_not_code() {
        for sql in [
            "SELECT q'[it's DELETE FROM t; UPDATE t SET a = 1;]' FROM dual;",
            "SELECT q'{TO_DATE('x')}', nq'<a'b>' FROM dual;",
            "SELECT 'DELETE FROM t;' /* DELETE FROM t; */ FROM dual; -- DELETE FROM t;\n",
            "SELECT t.\"COMMIT\", \"WM_CONCAT\" FROM t;",
            "PROMPT don't run\nREM it's TO_DATE('x')\nSELECT 1 FROM dual;",
        ] {
            clean(sql);
        }
    }

    #[test]
    fn ordinary_plsql_is_clean() {
        clean(
            "CREATE OR REPLACE PACKAGE BODY hr.pay AS\n  PROCEDURE raise_all(p_dept IN NUMBER, p_pct NUMBER DEFAULT 5) IS\n    l_rows SYS.ODCINUMBERLIST;\n    CURSOR c IS SELECT id FROM emp WHERE dept = p_dept FOR UPDATE;\n  BEGIN\n    OPEN c;\n    LOOP\n      FETCH c BULK COLLECT INTO l_rows LIMIT 500;\n      EXIT WHEN l_rows.COUNT = 0;\n      FORALL i IN 1 .. l_rows.COUNT\n        UPDATE emp SET sal = sal * (1 + p_pct / 100) WHERE id = l_rows(i);\n      COMMIT;\n    END LOOP;\n    CLOSE c;\n  EXCEPTION\n    WHEN OTHERS THEN\n      IF c%ISOPEN THEN\n        CLOSE c;\n      END IF;\n      BEGIN\n        log_error(1);\n      END;\n      RAISE;\n  END raise_all;\nEND pay;\n/\nGRANT EXECUTE ON hr.pay TO app;\n",
        );
    }

    #[test]
    fn offsets_point_at_the_source() {
        let sql = "-- é\nPROMPT don't\nSELECT 1 FROM dual;\nDELETE FROM emp;";
        let found = lint_oracle_sql(sql);
        assert_eq!(found.len(), 1);
        assert_eq!(&sql[found[0].start..found[0].end], "DELETE");
    }

    /// Four times the text takes about four times as long. Compared as a
    /// ratio so a slow machine passes.
    #[test]
    fn time_grows_with_the_text_not_its_square() {
        let shapes = [
            "BEGIN p; EXCEPTION WHEN OTHERS THEN BEGIN ",
            "SELECT COUNT(*) INTO n FROM t WHERE a NOT IN (SELECT b FROM (",
            "-- note\nREM it's\nUPDATE t SET a = 1;\n",
            "a / b; ",
            "/* x */ ",
            "FETCH c BULK COLLECT INTO TO_DATE( ",
        ];
        for shape in shapes {
            let time = |n: usize| {
                let sql = shape.repeat(n);
                (0..3)
                    .map(|_| {
                        let t = std::time::Instant::now();
                        std::hint::black_box(lint_oracle_sql(&sql));
                        t.elapsed()
                    })
                    .min()
                    .expect("three runs")
            };
            let small = time(1500).max(std::time::Duration::from_micros(500));
            let large = time(12000);
            assert!(large < small * 40, "{shape:?}: {small:?} -> {large:?}");
        }
    }

    #[test]
    fn half_typed_text_never_panics() {
        let sql = "CREATE TRIGGER t BEFORE UPDATE ON x BEGIN SELECT * INTO v FROM q'[a]' WHERE UPPER(a) = TO_DATE('é') AND b NOT IN (SELECT COUNT(*) INTO n; FETCH c BULK COLLECT INTO; EXECUTE IMMEDIATE 'SELECT = ' || LONG%ROWTYPE; END LOOP; END;";
        for (i, _) in sql.char_indices() {
            lint_oracle_sql(&sql[..i]);
            lint_oracle_sql(&sql[i..]);
        }
    }
}
