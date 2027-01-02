//! Runs the rules over a script.

use std::collections::HashSet;

use sqlly_lang::sqlformat::{MAX_INPUT_BYTES, SqlDialect};
use sqlly_lang::sqllex::{IdentQuote, NumberShape, StringShape, TokenKind};
use sqlly_lang::sqlmodel::{DatabaseType, is_builtin_function_in_any_dialect};

use super::blocks::{Block, Clause, ClauseKind, Item, Outline, Role, Source, SourceKind, outline};
use super::rule::Rule;
use super::schema::{Found, Table};
use super::script::{NONE, Script, Tag};
use super::suppress::Suppressions;
use super::{Case, Edit, Finding, Fix, Lines, LintInput, LintReport, NotChecked, NotCheckedReason};
use crate::query::group_by::ungrouped_columns;

/// Checks a script against every rule but `format`, which is
/// [`super::check_format`]'s work.
pub fn lint(input: LintInput<'_>) -> LintReport {
    let text = input.text;
    let mut report = LintReport::default();
    if text.len() > MAX_INPUT_BYTES {
        report.not_checked.push(NotChecked {
            start: 0,
            end: text.len(),
            reason: NotCheckedReason::TooLarge,
        });
        return report;
    }
    let script = Script::read(text, input.dialect);
    let lines = Lines::new(text);
    let suppressions = Suppressions::read(text, &script, &lines);
    let outline = outline(&script);

    let mut run = Run {
        s: &script,
        outline: &outline,
        input,
        procedural: procedural(&script),
        out: Vec::new(),
        branched: Vec::new(),
    };
    run.words();
    run.statements();
    run.created_names();
    run.cte_names();
    for block in &outline.blocks {
        if !block.branches {
            run.block(block);
        }
    }
    run.ungrouped();
    if input.schema.is_some() {
        run.tables();
    }
    let (mut findings, mut branched) = (run.out, run.branched);

    if let Some(severity) = input.rules.level(Rule::Suppression) {
        findings.extend(suppressions.problems.iter().map(|p| Finding {
            rule: Rule::Suppression,
            severity,
            start: p.start,
            end: p.end,
            detail: p.word.clone(),
            fix: None,
        }));
    }
    let before = findings.len();
    findings.retain(|f| !suppressions.covers(f.rule, f.start));
    report.suppressed = before - findings.len();
    findings.sort_by_key(|f| (f.start, f.rule, f.end));
    findings.dedup_by(|a, b| a.rule == b.rule && a.start == b.start && a.end == b.end);
    report.findings = findings;

    report.not_checked = script.not_checked.clone();
    let queries = outline.blocks.iter().filter(|b| b.branches);
    branched.extend(queries.map(|b| (b.select, b.end)));
    branched.sort_unstable();
    let mut covered = 0;
    for (start, end) in branched {
        // Only the outermost statement or query is listed.
        if start < covered {
            continue;
        }
        covered = end;
        report.not_checked.push(NotChecked {
            start: script.toks[start].start,
            end: script.toks[end - 1].end,
            reason: NotCheckedReason::TemplateBranches,
        });
    }
    report.not_checked.sort_by_key(|n| (n.start, n.end));
    if input.schema.is_none() {
        report.skipped = Rule::ALL
            .iter()
            .copied()
            .filter(|r| r.needs_schema() && input.rules.level(*r).is_some())
            .collect();
    }
    report
}

/// The script declares variables, which read like columns in its queries. In
/// T-SQL their `@` tells them apart.
fn procedural(s: &Script<'_>) -> bool {
    s.sql != SqlDialect::Tsql
        && (0..s.len()).any(|i| {
            s.is(i, "DECLARE")
                || (s.is_any(i, &["PROCEDURE", "FUNCTION", "TRIGGER", "PACKAGE"])
                    && s.after_any(i, &["CREATE", "ALTER", "REPLACE", "BODY", "EDITIONABLE"]))
        })
}

/// Units and format words that stand where a column could:
/// `DATEADD(day, …)`, `EXTRACT(year FROM …)`.
const UNIT_WORDS: &[&str] = &[
    "YEAR",
    "QUARTER",
    "MONTH",
    "WEEK",
    "ISO_WEEK",
    "ISOWEEK",
    "ISOYEAR",
    "DAY",
    "DAYOFYEAR",
    "DAYOFWEEK",
    "WEEKDAY",
    "HOUR",
    "MINUTE",
    "SECOND",
    "MILLISECOND",
    "MICROSECOND",
    "NANOSECOND",
    "EPOCH",
    "DOW",
    "DOY",
    "DECADE",
    "CENTURY",
    "MILLENNIUM",
    "TIMEZONE",
    "YY",
    "YYYY",
    "QQ",
    "Q",
    "MM",
    "M",
    "DY",
    "Y",
    "DD",
    "D",
    "WK",
    "WW",
    "DW",
    "W",
    "HH",
    "MI",
    "N",
    "SS",
    "S",
    "MS",
    "MCS",
    "NS",
    "BOTH",
    "LEADING",
    "TRAILING",
    "ISODOW",
    "JULIAN",
    "TZ",
    "TZOFFSET",
    "SUNDAY",
    "MONDAY",
    "TUESDAY",
    "WEDNESDAY",
    "THURSDAY",
    "FRIDAY",
    "SATURDAY",
];

/// Words of the language and of its types that some databases treat as
/// ordinary names. A column with such a name is passed over.
const PLAIN_WORDS: &[&str] = &[
    "UNBOUNDED",
    "PRECEDING",
    "FOLLOWING",
    "CURRENT",
    "ROW",
    "ROWS",
    "RANGE",
    "GROUPS",
    "TIES",
    "OTHERS",
    "NO",
    "WITHIN",
    "GROUP",
    "IGNORE",
    "RESPECT",
    "NULLS",
    "FIRST",
    "LAST",
    "ANY",
    "SOME",
    "SYMMETRIC",
    "ASYMMETRIC",
    "SIMILAR",
    "TO",
    "ILIKE",
    "RLIKE",
    "REGEXP",
    "GLOB",
    "DIV",
    "MOD",
    "XOR",
    "FILTER",
    "GROUPING",
    "SETS",
    "ROLLUP",
    "CUBE",
    "PRIOR",
    "NOCYCLE",
    "SIBLINGS",
    "KEEP",
    "BULK",
    "COLLECT",
    "NOTNULL",
    "ISNULL",
    "PLACING",
    "VARYING",
    "MATCHES",
    "UESCAPE",
    "EXCLUDE",
    "EXCEPT",
    "REPLACE",
    "RENAME",
    "DISTINCT",
    "SEPARATOR",
    "ARRAY",
    "STRUCT",
    "AT",
    "LOCAL",
    "TIES",
    "ONLY",
    "PERCENT",
    "WITHOUT",
    "OVERLAPS",
    "ESCAPE",
    "ORDINALITY",
    "ASC",
    "DESC",
    "INT",
    "INTEGER",
    "BIGINT",
    "SMALLINT",
    "TINYINT",
    "BIT",
    "DATE",
    "TIME",
    "DATETIME",
    "DATETIME2",
    "SMALLDATETIME",
    "DATETIMEOFFSET",
    "TIMESTAMP",
    "TIMESTAMPTZ",
    "VARCHAR",
    "VARCHAR2",
    "NVARCHAR",
    "CHAR",
    "NCHAR",
    "CHARACTER",
    "TEXT",
    "DECIMAL",
    "NUMERIC",
    "NUMBER",
    "FLOAT",
    "REAL",
    "DOUBLE",
    "PRECISION",
    "MONEY",
    "UUID",
    "UNIQUEIDENTIFIER",
    "JSON",
    "JSONB",
    "XML",
    "BOOLEAN",
    "BOOL",
    "SIGNED",
    "UNSIGNED",
    "STRING",
    "BINARY",
    "VARBINARY",
    "MAX",
    "SMALLMONEY",
    "SYSNAME",
    "NTEXT",
    "IMAGE",
    "SQL_VARIANT",
    "HIERARCHYID",
    "GEOGRAPHY",
    "GEOMETRY",
    "ROWVERSION",
    // `MATCH … AGAINST ('x' IN NATURAL LANGUAGE MODE WITH QUERY EXPANSION)`.
    "NATURAL",
    "LANGUAGE",
    "MODE",
    "QUERY",
    "EXPANSION",
];

/// Values every query can read without a table having such a column.
const PSEUDO_COLUMNS: &[&str] = &[
    "ROWNUM",
    "ROWID",
    "LEVEL",
    "SYSDATE",
    "SYSTIMESTAMP",
    "USER",
    "UID",
    "CTID",
    "XMIN",
    "XMAX",
    "CMIN",
    "CMAX",
    "OID",
    "TABLEOID",
    "_ROWID_",
    "ORA_ROWSCN",
    "CONNECT_BY_ISLEAF",
    "CONNECT_BY_ISCYCLE",
    "NEXTVAL",
    "CURRVAL",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_TIMESTAMP",
    "CURRENT_USER",
    "SESSION_USER",
    "SYSTEM_USER",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "CURRENT_ROLE",
    "CURRENT_SCHEMA",
    "CURRENT_CATALOG",
    "_PARTITIONTIME",
    "_PARTITIONDATE",
    "_TABLE_SUFFIX",
    "_FILE_NAME",
    "_METADATA",
    "_PART",
    "_PART_INDEX",
    "_PARTITION_ID",
    "_PARTITION_VALUE",
    "_SAMPLE_FACTOR",
    "_PATH",
    "_FILE",
    "_TABLE",
    "_DATABASE",
    "$ACTION",
    "TRUE",
    "FALSE",
    "NULL",
    "DEFAULT",
    "UNKNOWN",
    "MAXVALUE",
    "EXCLUDED",
];

struct Run<'r, 'a> {
    s: &'r Script<'a>,
    outline: &'r Outline,
    input: LintInput<'a>,
    procedural: bool,
    out: Vec<Finding>,
    /// Each UPDATE and DELETE with template branches inside, as tokens.
    branched: Vec<(usize, usize)>,
}

/// A column written without its table.
struct Bare {
    at: usize,
    name: String,
    /// In GROUP BY or ORDER BY, where a select alias comes first.
    may_be_alias: bool,
    /// In ORDER BY, which also sorts by a column of the select list.
    in_order: bool,
}

impl<'a> Run<'_, 'a> {
    fn on(&self, rule: Rule) -> bool {
        self.input.rules.level(rule).is_some()
    }

    fn span(&self, from: usize, to: usize) -> (usize, usize) {
        (self.s.toks[from].start, self.s.toks[to].end)
    }

    /// Reports tokens `from..=to`.
    fn add(&mut self, rule: Rule, from: usize, to: usize, detail: String, fix: Option<Fix>) {
        let Some(severity) = self.input.rules.level(rule) else {
            return;
        };
        let (start, end) = self.span(from, to);
        self.out.push(Finding {
            rule,
            severity,
            start,
            end,
            detail,
            fix,
        });
    }

    fn replace(&self, from: usize, to: usize, text: impl Into<String>, safe: bool) -> Fix {
        let (start, end) = self.span(from, to);
        Fix {
            safe,
            edits: vec![Edit {
                start,
                end,
                text: text.into(),
            }],
        }
    }

    fn insert(&self, before: usize, word: &str, safe: bool) -> Fix {
        let at = self.s.toks[before].start;
        Fix {
            safe,
            edits: vec![Edit {
                start: at,
                end: at,
                text: format!("{word} "),
            }],
        }
    }

    /// `word` in the case the script writes its keywords in.
    fn in_case(&self, like: usize, word: &str) -> String {
        if self.s.toks[like].text.chars().any(|c| c.is_lowercase()) {
            word.to_ascii_lowercase()
        } else {
            word.to_ascii_uppercase()
        }
    }

    // ── Rules that look at a few words ─────────────────────────────────

    fn words(&mut self) {
        let s = self.s;
        let wanted = self.input.rules.not_equal.text();
        for i in 0..s.len() {
            let tok = s.toks[i];
            match tok.kind {
                TokenKind::Operator if matches!(tok.text, "<>" | "!=") && tok.text != wanted => {
                    // PostgreSQL reads `!=-` as one operator, so keep apart
                    // what follows directly.
                    let glued = s
                        .toks
                        .get(i + 1)
                        .is_some_and(|n| n.start == tok.end && n.kind == TokenKind::Operator);
                    let text = if glued {
                        format!("{wanted} ")
                    } else {
                        wanted.to_string()
                    };
                    let fix = self.replace(i, i, text, true);
                    self.add(Rule::NotEqual, i, i, wanted.to_string(), Some(fix));
                }
                TokenKind::Operator if tok.text == "||" && s.sql == SqlDialect::Mysql => {
                    self.add(Rule::PipeIsOr, i, i, String::new(), None);
                }
                _ => {}
            }
            if s.word(i).is_none() {
                continue;
            }
            if s.is(i, "UNION") && !s.is_any(i + 1, &["ALL", "DISTINCT"]) {
                self.add(Rule::UnionDistinct, i, i, String::new(), None);
            } else if s.is(i, "NOT") && s.is(i + 1, "IN") && s.opens_query(i + 2) {
                self.add(Rule::NotInSubquery, i, i + 1, String::new(), None);
            } else if s.sql == SqlDialect::Tsql
                && s.is_any(i, &["NOLOCK", "READUNCOMMITTED"])
                && i > 0
                && matches!(s.kind(i - 1), Some(TokenKind::LParen | TokenKind::Comma))
            {
                self.add(Rule::NolockHint, i, i, String::new(), None);
            }
        }
    }

    // ── UPDATE and DELETE ──────────────────────────────────────────────

    fn statements(&mut self) {
        let s = self.s;
        for i in 0..s.len() {
            let update = s.is(i, "UPDATE");
            if !(update || s.is(i, "DELETE"))
                || s.kind(i + 1) == Some(TokenKind::LParen)
                || s.after_any(
                    i,
                    &[
                        "ON", "KEY", "FOR", "OF", "AFTER", "BEFORE", "OR", "DO", "GRANT", "REVOKE",
                        "ALL", "NO", "MATCHED",
                    ],
                )
                || (i > 0 && s.kind(i - 1) == Some(TokenKind::Comma))
            {
                continue;
            }
            let target = if !update && s.is(i + 1, "FROM") {
                i + 2
            } else {
                i + 1
            };
            // `THEN DELETE` and `THEN UPDATE SET` are branches of a MERGE.
            if (!update && target == i + 1 && s.after_any(i, &["THEN"]))
                || s.is_any(target, &["SET", "STATISTICS", "ON", "OF", "TOP", "AS"])
                || !(s.is_name(target)
                    || s.tag(target).is_some()
                    || s.kind(target) == Some(TokenKind::Keyword))
                || s.toks[target].text.starts_with(['#', '@'])
            {
                continue;
            }
            let (mut set, mut limited, mut test) = (!update, false, None);
            let mut end = target;
            while end < s.len() {
                match s.kind(end) {
                    Some(TokenKind::Semicolon | TokenKind::RParen) => break,
                    Some(TokenKind::LParen) => {
                        // `UPDATE q SET … FROM (SELECT … WHERE …) q` changes
                        // the rows the query picks.
                        limited |= s.sql == SqlDialect::Tsql
                            && s.opens_query(end)
                            && s.after_any(end, &["FROM"]);
                        end = s.next(end);
                        continue;
                    }
                    _ => {}
                }
                if update && !set && s.is(end, "SET") {
                    set = true;
                } else if s.is(end, "WHERE") {
                    test = Some(end + 1);
                } else if s.is_any(end, &["LIMIT", "JOIN"]) || s.tag(end) == Some(Tag::Opaque) {
                    limited = true;
                } else if s.is_any(
                    end,
                    &[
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
                        "BEGIN",
                        "COMMIT",
                        "ROLLBACK",
                        "RETURN",
                        "PRINT",
                        "WHILE",
                        "TRUNCATE",
                        "SET",
                        "GO",
                        "RETURNING",
                        "OPTION",
                    ],
                ) && s.kind(end + 1) != Some(TokenKind::LParen)
                {
                    break;
                }
                end += 1;
            }
            let branches = s.branches_between(
                s.toks[i].start,
                s.toks.get(end).map_or(usize::MAX, |t| t.start),
            );
            let open = test.is_none() && set && !limited && !self.changes_cte(i, target);
            let inside = s.branches_between(s.toks[i].start, s.toks[end - 1].start);
            if set && (inside || (branches && open)) {
                self.branched.push((i, end));
            }
            match test {
                Some(start) => self.tests(start, end),
                None if open && !branches => {
                    let name = s.name(target);
                    self.add(Rule::MissingWhere, i, target, name, None);
                }
                None => {}
            }
        }
    }

    /// The UPDATE or DELETE at `at` works on a query named in the same
    /// statement, which picks the rows.
    fn changes_cte(&self, at: usize, target: usize) -> bool {
        let name = self.s.name(target);
        self.s.kind(target + 1) != Some(TokenKind::Dot)
            && self
                .outline
                .ctes
                .iter()
                .any(|c| (c.scope.0..c.scope.1).contains(&at) && c.name.eq_ignore_ascii_case(&name))
    }

    /// Comparisons that can never be true, in a condition.
    fn tests(&mut self, start: usize, end: usize) {
        let s = self.s;
        let mut i = start;
        while i < end {
            if s.opens_query(i) {
                i = s.next(i);
                continue;
            }
            let op = s.toks[i].text;
            let equal = op == "=";
            if (equal || matches!(op, "<>" | "!=")) && i > start && i + 1 < end {
                let value = s.toks[i + 1];
                if s.is(i + 1, "NULL") {
                    let words = if equal { "is null" } else { "is not null" };
                    let words = self.in_case(i + 1, words);
                    let glued = s.toks[i - 1].end == s.toks[i].start;
                    let words = if glued { format!(" {words}") } else { words };
                    let fix = self.replace(i, i + 1, words, false);
                    self.add(Rule::NullComparison, i, i + 1, String::new(), Some(fix));
                } else if s.sql == SqlDialect::Oracle
                    && value.kind == TokenKind::StringLit(StringShape::Plain)
                    && value.text == "''"
                {
                    self.add(Rule::EmptyStringIsNull, i, i + 1, String::new(), None);
                }
            }
            i += 1;
        }
    }

    // ── Names being given ──────────────────────────────────────────────

    fn check_name(&mut self, at: usize, case: Case) {
        let name = self.s.name(at);
        // Temporary tables and variables carry their own marks.
        let bare = name.trim_start_matches(['#', '@']);
        if !bare.is_empty() && !case.accepts(bare) {
            self.add(Rule::Naming, at, at, format!("{name}: {}", case.id()), None);
        }
    }

    fn cte_names(&mut self) {
        let case = self.input.rules.naming.ctes;
        for cte in &self.outline.ctes {
            self.check_name(cte.at, case);
        }
    }

    fn created_names(&mut self) {
        if !self.on(Rule::Naming) {
            return;
        }
        let s = self.s;
        let naming = &self.input.rules.naming;
        for i in 0..s.len() {
            let Some((kind, at)) = created(s, i).filter(|(kind, _)| !s.is(*kind, "SYNONYM")) else {
                continue;
            };
            self.check_name(at, naming.tables);
            let name = s.name(at).to_lowercase();
            if let Some(prefix) = naming
                .banned_prefixes
                .iter()
                .find(|p| !p.is_empty() && name.starts_with(&p.to_lowercase()))
            {
                self.add(Rule::Naming, at, at, format!("{prefix}…"), None);
            }
            let open = at + 1;
            if !s.is(kind, "TABLE")
                || s.kind(open) != Some(TokenKind::LParen)
                || s.toks[open].partner == NONE
                || s.opens_query(open)
            {
                continue;
            }
            let close = s.toks[open].partner;
            let mut first = open + 1;
            let mut k = first;
            while k <= close {
                if k == close || s.kind(k) == Some(TokenKind::Comma) {
                    let column = first < k
                        && s.is_name(first)
                        && !s.is_any(
                            first,
                            &[
                                "CONSTRAINT",
                                "PRIMARY",
                                "FOREIGN",
                                "UNIQUE",
                                "CHECK",
                                "INDEX",
                                "KEY",
                                "EXCLUDE",
                                "LIKE",
                                "PERIOD",
                                "FULLTEXT",
                                "SPATIAL",
                                "PROJECTION",
                            ],
                        );
                    if column {
                        self.check_name(first, naming.columns);
                    }
                    first = k + 1;
                }
                k = s.next(k);
            }
        }
    }

    // ── One query ──────────────────────────────────────────────────────

    fn block(&mut self, block: &Block) {
        self.select_list(block);
        self.sources(block);
        for (start, end) in block.tests() {
            self.tests(start, end);
        }
        for kind in [ClauseKind::Group, ClauseKind::Order] {
            if let Some(clause) = block.clause(kind) {
                self.positions(clause);
            }
        }
        self.limit(block);
        self.columns(block);
    }

    fn select_list(&mut self, block: &Block) {
        let s = self.s;
        // `CREATE VIEW v (a, b) AS SELECT`, `WITH q (a) AS (SELECT`.
        let mut before = block.select;
        if before > 0 && s.kind(before - 1) == Some(TokenKind::LParen) {
            before -= 1;
        }
        let mut names_given =
            before > 1 && s.is(before - 1, "AS") && s.kind(before - 2) == Some(TokenKind::RParen);
        // `FROM (SELECT …) q (a, b)`.
        if block.role == Role::Derived {
            let mut after = block.end + 1;
            if s.is(after, "AS") {
                after += 1;
            }
            names_given |= s.is_name(after) && s.kind(after + 1) == Some(TokenKind::LParen);
        }
        let needs_names = matches!(block.role, Role::Statement | Role::Cte | Role::Derived)
            && !block.after_set
            && !names_given
            && (block.items.len() > 1 || block.role != Role::Statement)
            && !self.procedural;
        for item in &block.items {
            if let Some(star) = item.star {
                if block.role != Role::Exists && !block.sources.is_empty() {
                    self.star(block, item, star);
                }
                continue;
            }
            if let Some(alias) = &item.alias {
                self.check_name(alias.at, self.input.rules.naming.aliases);
                if !alias.explicit {
                    let word = self.in_case(block.select, "as");
                    let fix = self.insert(alias.at, &word, true);
                    let name = s.name(alias.at);
                    self.add(Rule::ColumnAliasAs, alias.at, alias.at, name, Some(fix));
                }
            } else if !item.named && needs_names {
                self.add(
                    Rule::ExpressionAlias,
                    item.start,
                    item.end - 1,
                    String::new(),
                    None,
                );
            }
        }
    }

    fn cte(&self, block: &Block, source: &Source) -> bool {
        source.kind == SourceKind::Table
            && source.name.len() == 1
            && self.outline.ctes.iter().any(|c| {
                (c.scope.0..c.scope.1).contains(&block.select)
                    && c.name.eq_ignore_ascii_case(&source.name[0])
            })
    }

    /// The table a source reads, when its columns are known.
    fn table(&self, block: &Block, source: &Source) -> Option<&'a Table> {
        let schema = self.input.schema?;
        if source.kind != SourceKind::Table || self.cte(block, source) {
            return None;
        }
        match schema.find(&source.name) {
            Found::Table(table) if !table.columns.is_empty() => Some(table),
            _ => None,
        }
    }

    fn star(&mut self, block: &Block, item: &Item, star: usize) {
        let s = self.s;
        let owner = (star > item.start).then(|| s.name(star - 2));
        let covered: Vec<&Source> = block
            .sources
            .iter()
            .filter(|source| {
                owner.as_ref().is_none_or(|owner| {
                    source
                        .handle(s)
                        .is_some_and(|h| h.eq_ignore_ascii_case(owner))
                })
            })
            .collect();
        if self.input.rules.star_from_cte
            && !covered.is_empty()
            && covered
                .iter()
                .all(|c| c.kind == SourceKind::Query || self.cte(block, c))
        {
            return;
        }
        let plain = item.end == star + 1 && !block.merges_columns && !covered.is_empty();
        let fix = plain
            .then(|| self.expanded(block, &covered))
            .flatten()
            .map(|list| self.replace(item.start, star, list, false));
        self.add(Rule::SelectStar, item.start, star, String::new(), fix);
    }

    fn expanded(&self, block: &Block, covered: &[&Source]) -> Option<String> {
        let s = self.s;
        let engine = engine(s.sql);
        let mut out = Vec::new();
        for source in covered {
            let table = self.table(block, source)?;
            let handle = match source.alias {
                Some(at) => s.toks[at].text.to_string(),
                None => s.toks[source.end - 1].text.to_string(),
            };
            for column in &table.columns {
                let column = engine.quote_identifier_if_needed(column);
                out.push(if block.sources.len() > 1 {
                    format!("{handle}.{column}")
                } else {
                    column.into_owned()
                });
            }
        }
        (!out.is_empty()).then(|| out.join(", "))
    }

    fn sources(&mut self, block: &Block) {
        let s = self.s;
        for &comma in &block.commas {
            // A function, a nested table or LATERAL reads the row before it.
            let next = block.sources.iter().find(|x| x.start > comma);
            let own = next.is_some_and(|x| {
                matches!(
                    x.kind,
                    SourceKind::Table | SourceKind::Template | SourceKind::Query
                )
            });
            if own && !s.is(comma + 1, "LATERAL") {
                self.add(Rule::ImplicitJoin, comma, comma, String::new(), None);
            }
        }
        for join in &block.joins {
            if join.needs_condition && !join.has_condition {
                self.add(
                    Rule::JoinWithoutCondition,
                    join.at,
                    join.at,
                    String::new(),
                    None,
                );
            }
            // `{{ var('join') }} JOIN`: the tag may be the kind of join.
            let after_tag =
                join.at > 0 && s.tag(join.at - 1).is_some_and(|tag| tag != Tag::Relation);
            if !join.has_kind && !after_tag {
                let word = self.in_case(join.at, "inner");
                let fix = self.insert(join.at, &word, true);
                self.add(Rule::JoinType, join.at, join.at, String::new(), Some(fix));
            }
        }
        for source in &block.sources {
            match source.alias {
                Some(at) => self.check_name(at, self.input.rules.naming.aliases),
                None if block.sources.len() > 1
                    && matches!(source.kind, SourceKind::Table | SourceKind::Template) =>
                {
                    self.add(
                        Rule::TableAlias,
                        source.start,
                        source.end - 1,
                        source.name.last().cloned().unwrap_or_default(),
                        None,
                    );
                }
                None => {}
            }
        }
    }

    fn positions(&mut self, clause: Clause) {
        let s = self.s;
        let mut i = clause.start;
        while i < clause.end {
            let first = i == clause.start || s.kind(i - 1) == Some(TokenKind::Comma);
            let last = i + 1 >= clause.end
                || s.kind(i + 1) == Some(TokenKind::Comma)
                || s.is_any(i + 1, &["ASC", "DESC", "NULLS"]);
            if first && last && s.kind(i) == Some(TokenKind::Number(NumberShape::Integer)) {
                let text = s.toks[i].text.to_string();
                self.add(Rule::PositionalReference, i, i, text, None);
            }
            i = s.next(i);
        }
    }

    fn limit(&mut self, block: &Block) {
        let s = self.s;
        if block.clause(ClauseKind::Order).is_some()
            || block.sources.is_empty()
            || block.before_set
            || block.after_set
            || block.opaque
            || block.role == Role::Exists
        {
            return;
        }
        let at = match (block.top, block.clause(ClauseKind::Limit)) {
            (Some(top), _) => top,
            // `LIMIT 0` asks for the columns only.
            (None, Some(limit)) if !s.is_text(limit.start, "0") => limit.start - 1,
            _ => return,
        };
        self.add(Rule::LimitWithoutOrder, at, at, String::new(), None);
    }

    // ── Columns ────────────────────────────────────────────────────────

    /// The columns a query names, without those of the queries inside it.
    fn bare_columns(&self, block: &Block) -> Vec<Bare> {
        let mut out = Vec::new();
        for item in &block.items {
            let end = match &item.alias {
                Some(alias) if alias.at > item.start => alias.at,
                _ => item.end,
            };
            // `name = expression` gives a name first.
            let start = match &item.alias {
                Some(alias) if alias.at == item.start => item.start + 2,
                _ => item.start,
            };
            self.bare_in(start, end, false, &mut out);
        }
        for (start, end) in block.tests() {
            self.bare_in(start, end, false, &mut out);
        }
        for kind in [ClauseKind::Group, ClauseKind::Having, ClauseKind::Order] {
            // After UNION, ORDER BY sorts by the names of the first query.
            if kind == ClauseKind::Order && block.after_set {
                continue;
            }
            if let Some(clause) = block.clause(kind) {
                let alias = kind != ClauseKind::Having;
                let from = out.len();
                self.bare_in(clause.start, clause.end, alias, &mut out);
                for column in &mut out[from..] {
                    column.in_order = kind == ClauseKind::Order;
                }
            }
        }
        out
    }

    fn bare_in(&self, start: usize, end: usize, may_be_alias: bool, out: &mut Vec<Bare>) {
        let s = self.s;
        // In these a double-quoted word is a string.
        let quoted_text = matches!(
            s.sql,
            SqlDialect::Mysql | SqlDialect::Bigquery | SqlDialect::Databricks | SqlDialect::Sqlite
        );
        let mut i = start;
        while i < end {
            if s.opens_query(i) {
                i = s.next(i);
                continue;
            }
            let at = i;
            i += 1;
            let Some(TokenKind::Ident(quote)) = s.kind(at) else {
                continue;
            };
            let next = s.toks.get(at + 1);
            let part_of_more = matches!(
                next.map(|t| t.kind),
                Some(TokenKind::Dot | TokenKind::LParen | TokenKind::StringLit(_))
            ) || next.is_some_and(|t| matches!(t.text, "=>" | ":=" | ":"));
            let after = at > 0
                && (matches!(s.kind(at - 1), Some(TokenKind::Dot))
                    || matches!(s.toks[at - 1].text, "::" | ":" | "@" | "$")
                    || s.after_any(
                        at,
                        &[
                            "AS", "OVER", "COLLATE", "INTERVAL", "ZONE", "SEPARATOR", "USING",
                            "ESCAPE",
                        ],
                    )
                    // `INTERVAL 3 day`, and an alias this did not understand.
                    || matches!(
                        s.kind(at - 1),
                        Some(
                            TokenKind::Number(_)
                                | TokenKind::StringLit(_)
                                | TokenKind::RParen
                                | TokenKind::Ident(_)
                        )
                    ));
            if part_of_more || after || (quote == IdentQuote::DoubleQuote && quoted_text) {
                continue;
            }
            let name = s.name(at);
            let bare = quote == IdentQuote::None;
            // Snowflake and Redshift also take `days` and `hours`.
            let singular = name.strip_suffix(['s', 'S']).unwrap_or(&name);
            if bare
                && (name.starts_with(['@', '#', '$', ':'])
                    || UNIT_WORDS.iter().any(|w| w.eq_ignore_ascii_case(singular))
                    || [UNIT_WORDS, PLAIN_WORDS, PSEUDO_COLUMNS]
                        .iter()
                        .any(|list| list.iter().any(|w| w.eq_ignore_ascii_case(&name)))
                    || is_builtin_function_in_any_dialect(&name))
            {
                continue;
            }
            out.push(Bare {
                at,
                name,
                may_be_alias,
                in_order: false,
            });
        }
    }

    fn columns(&mut self, block: &Block) {
        let rules = [
            Rule::UnqualifiedColumn,
            Rule::UnknownColumn,
            Rule::AmbiguousColumn,
        ];
        if !rules.iter().any(|r| self.on(*r)) || block.sources.is_empty() {
            return;
        }
        let s = self.s;
        let several = block.sources.len() > 1;
        let tables: Vec<Option<&Table>> = block
            .sources
            .iter()
            .map(|source| self.table(block, source))
            .collect();
        let all_known = tables.iter().all(Option::is_some);
        // The names the select list gives, and those of the columns it reads.
        let mut aliases = HashSet::new();
        let mut selected = HashSet::new();
        for item in &block.items {
            let at = item.alias.as_ref().map_or(item.end - 1, |a| a.at);
            let name = s.name(at).trim_matches('\'').to_lowercase();
            let column = item.alias.is_none()
                && (item.end == item.start + 1 || s.kind(at - 1) == Some(TokenKind::Dot));
            if column {
                selected.insert(name);
            } else if item.alias.is_some() || (item.named && s.is_name(at)) {
                aliases.insert(name);
            }
        }
        // `row_to_json(o)` passes a whole row.
        let handles: HashSet<String> = block
            .sources
            .iter()
            .filter_map(|source| source.handle(s))
            .map(|name| name.to_lowercase())
            .collect();
        // A query inside another may read the outer one's columns, and one
        // that reads a table built from template text may read anything.
        let alone = matches!(
            block.role,
            Role::Statement | Role::Insert | Role::Cte | Role::Derived
        );
        // The names of a lambda (`x -> x + 1`) read like columns.
        let lambdas = matches!(
            s.sql,
            SqlDialect::ClickHouse | SqlDialect::Databricks | SqlDialect::Snowflake
        ) && (block.select..block.end).any(|i| s.is_text(i, "->"));
        // USING and NATURAL leave one column where there were two.
        let bare = if block.merges_columns || lambdas {
            Vec::new()
        } else {
            self.bare_columns(block)
        };
        for column in &bare {
            let key = column.name.to_lowercase();
            if (column.may_be_alias && aliases.contains(&key))
                || (column.in_order && selected.contains(&key))
            {
                continue;
            }
            let owners: Vec<usize> = (0..tables.len())
                .filter(|&i| tables[i].is_some_and(|t| t.has(&column.name)))
                .collect();
            // Several databases let any clause use an alias of the list.
            if owners.is_empty() && (aliases.contains(&key) || handles.contains(&key)) {
                continue;
            }
            let (at, name) = (column.at, column.name.clone());
            if owners.len() > 1 {
                let names: Vec<String> = owners
                    .iter()
                    .filter_map(|&i| block.sources[i].handle(s))
                    .collect();
                let detail = format!("{name}: {}", names.join(", "));
                self.add(Rule::AmbiguousColumn, at, at, detail, None);
            } else if owners.is_empty() && all_known && alone && !self.procedural {
                self.add(Rule::UnknownColumn, at, at, name, None);
            } else if several && (!self.procedural || owners.len() == 1) {
                let fix = match owners[..] {
                    [owner] if all_known => Some({
                        let source = &block.sources[owner];
                        let handle = source.alias.unwrap_or(source.end - 1);
                        let start = s.toks[at].start;
                        Fix {
                            safe: false,
                            edits: vec![Edit {
                                start,
                                end: start,
                                text: format!("{}.", s.toks[handle].text),
                            }],
                        }
                    }),
                    _ => None,
                };
                self.add(Rule::UnqualifiedColumn, at, at, name, fix);
            }
        }
        if self.on(Rule::UnknownColumn) {
            self.qualified(block, &tables);
        }
    }

    /// `alias.column`, where the alias is a table of this very query.
    fn qualified(&mut self, block: &Block, tables: &[Option<&Table>]) {
        let s = self.s;
        let mut i = block.select + 1;
        while i + 2 < block.end {
            if s.opens_query(i) {
                i = s.next(i);
                continue;
            }
            let at = i;
            i += 1;
            let chain = s.is_name(at)
                && s.kind(at + 1) == Some(TokenKind::Dot)
                && s.is_name(at + 2)
                && s.kind(at + 3) != Some(TokenKind::Dot)
                && s.kind(at + 3) != Some(TokenKind::LParen)
                && (at == 0 || s.kind(at - 1) != Some(TokenKind::Dot));
            let named_source = block
                .sources
                .iter()
                .any(|source| (source.start..source.end).contains(&at));
            if !chain || named_source {
                continue;
            }
            let handle = s.name(at);
            let mut owners = block.sources.iter().enumerate().filter(|(_, source)| {
                source
                    .handle(s)
                    .is_some_and(|h| h.eq_ignore_ascii_case(&handle))
            });
            let (Some((owner, _)), None) = (owners.next(), owners.next()) else {
                continue;
            };
            let column = s.name(at + 2);
            let pseudo = PSEUDO_COLUMNS
                .iter()
                .any(|w| w.eq_ignore_ascii_case(&column));
            if let Some(table) = tables[owner]
                && !table.has(&column)
                && !pseudo
            {
                let detail = format!("{handle}.{column}");
                self.add(Rule::UnknownColumn, at + 2, at + 2, detail, None);
            }
        }
    }

    // ── Rules that use other analyses ──────────────────────────────────

    /// The app's own GROUP BY analysis, one query at a time: it copies the
    /// text it is given for every SELECT in it.
    fn ungrouped(&mut self) {
        let Some(severity) = self.input.rules.level(Rule::UngroupedColumn) else {
            return;
        };
        let s = self.s;
        // SQLite takes the value of any row of the group.
        if s.sql == SqlDialect::Sqlite {
            return;
        }
        let keys_decide = matches!(s.sql, SqlDialect::Postgresql | SqlDialect::Mysql);
        let outline = self.outline;
        let mut covered = 0;
        for block in &outline.blocks {
            // The analysis reads the queries inside this one too.
            if block.select < covered {
                continue;
            }
            covered = block.end;
            if block.branches || block.opaque {
                continue;
            }
            let (start, end) = self.span(block.select, block.end - 1);
            let sql = &self.input.text[start..end];
            for finding in ungrouped_columns(sql) {
                let keys = finding
                    .group_by_list
                    .and_then(|(from, to)| sql.get(from..to))
                    .unwrap_or("");
                if groups_by_position(keys) {
                    continue;
                }
                let fix = inserted(sql, &finding.fixed_sql, finding.fixed_cursor).map(|text| {
                    let at = start + finding.fixed_cursor - text.len();
                    Fix {
                        safe: false,
                        edits: vec![Edit {
                            start: at,
                            end: at,
                            text,
                        }],
                    }
                });
                for column in finding.missing {
                    // CURRENT_USER, NULL, and variables of a routine.
                    let value = PSEUDO_COLUMNS
                        .iter()
                        .any(|w| w.eq_ignore_ascii_case(&column.text))
                        || (self.procedural && !column.text.contains('.'));
                    if value || (keys_decide && may_follow_from_key(keys, &column.text)) {
                        continue;
                    }
                    self.out.push(Finding {
                        rule: Rule::UngroupedColumn,
                        severity,
                        start: start + column.start,
                        end: start + column.end,
                        detail: column.text,
                        fix: fix.clone(),
                    });
                }
            }
        }
    }

    /// Tables the schema does not have.
    fn tables(&mut self) {
        let Some(schema) = self.input.schema else {
            return;
        };
        if !self.on(Rule::UnknownTable) {
            return;
        }
        let made = made_here(self.s);
        let outline = self.outline;
        for block in outline.blocks.iter().filter(|b| !b.branches) {
            for source in &block.sources {
                let Some(name) = source.name.last() else {
                    continue;
                };
                if source.kind != SourceKind::Table
                    || name.is_empty()
                    || name.starts_with(['#', '@', ':'])
                    || made.contains(&name.to_lowercase())
                    || self.cte(block, source)
                    || is_system(&source.name, self.s.sql)
                {
                    continue;
                }
                if matches!(schema.find(&source.name), Found::Missing) {
                    self.add(
                        Rule::UnknownTable,
                        source.start,
                        source.end - 1,
                        source.name.join("."),
                        None,
                    );
                }
            }
        }
    }
}

/// The words TABLE, VIEW or SYNONYM and the name of what the CREATE at `i`
/// makes.
pub(super) fn created(s: &Script<'_>, i: usize) -> Option<(usize, usize)> {
    if !s.is(i, "CREATE") {
        return None;
    }
    // MySQL writes ALGORITHM, DEFINER and SQL SECURITY before VIEW.
    let kind = (i + 1..(i + 16).min(s.len()))
        .take_while(|&k| s.kind(k) != Some(TokenKind::Semicolon))
        .find(|&k| {
            s.is_any(
                k,
                &[
                    "TABLE",
                    "VIEW",
                    "SYNONYM",
                    "INDEX",
                    "TRIGGER",
                    "FUNCTION",
                    "PROCEDURE",
                    "PROC",
                ],
            )
        })
        .filter(|&k| {
            s.is_any(k, &["TABLE", "VIEW", "SYNONYM"]) && !s.after_any(k, &["ON", "AS"])
        })?;
    let mut at = kind + 1;
    if s.is(at, "IF") {
        at += 3;
    }
    while s.kind(at + 1) == Some(TokenKind::Dot) {
        at += 2;
    }
    s.is_name(at).then_some((kind, at))
}

/// Whether a GROUP BY list names its columns by position, or takes them all.
fn groups_by_position(keys: &str) -> bool {
    keys.split(',')
        .filter_map(|key| key.split_whitespace().next())
        .any(|key| key.eq_ignore_ascii_case("ALL") || key.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether the list may hold the primary key of the column's table, which is
/// enough for PostgreSQL and MySQL. The key is not known here, so a name that
/// ends in `id` counts as one.
fn may_follow_from_key(keys: &str, column: &str) -> bool {
    let parts = |written: &str| {
        let name = written.replace(['"', '`'], "").to_lowercase();
        match name.rsplit_once('.') {
            Some((owner, last)) => (owner.to_string(), last.to_string()),
            None => (String::new(), name),
        }
    };
    let (owner, _) = parts(column);
    keys.split(',').any(|key| {
        let (of, last) = parts(key.trim());
        last.ends_with("id") && (owner.is_empty() || of.is_empty() || owner == of)
    })
}

/// Tables and views the script itself makes.
fn made_here(s: &Script<'_>) -> HashSet<String> {
    let mut out = HashSet::new();
    for i in 0..s.len() {
        if !s.is_any(i, &["TABLE", "VIEW", "INTO", "SYNONYM"]) {
            continue;
        }
        // `INSERT INTO` and `ALTER TABLE` name tables that must exist.
        if s.after_any(i, &["INSERT", "MERGE", "ALTER", "DROP", "TRUNCATE"]) {
            continue;
        }
        let mut at = i + 1;
        if s.is(at, "IF") {
            at += 3;
        }
        while s.kind(at + 1) == Some(TokenKind::Dot) {
            at += 2;
        }
        if at < s.len() {
            out.insert(s.name(at).to_lowercase());
        }
    }
    out
}

/// Names every server has that are no part of a team's schema.
fn is_system(name: &[String], sql: SqlDialect) -> bool {
    const SCHEMAS: &[&str] = &[
        "information_schema",
        "sys",
        "pg_catalog",
        "pg_toast",
        "mysql",
        "performance_schema",
        "system",
        "account_usage",
        "snowflake",
    ];
    let prefixes: &[&str] = match sql {
        SqlDialect::Postgresql => &["pg_"],
        SqlDialect::Redshift => &["pg_", "stl_", "stv_", "svl_", "svv_", "sys_"],
        SqlDialect::Sqlite => &["sqlite_"],
        SqlDialect::Oracle => &["all_", "dba_", "user_", "v$", "gv$"],
        SqlDialect::Tsql => &["sys"],
        _ => &[],
    };
    const TABLES: &[&str] = &["dual", "inserted", "deleted", "new", "old", "excluded"];
    let Some((table, before)) = name.split_last() else {
        return false;
    };
    let table = table.to_lowercase();
    before
        .iter()
        .any(|p| SCHEMAS.contains(&p.to_lowercase().as_str()))
        || TABLES.contains(&table.as_str())
        || prefixes.iter().any(|p| table.starts_with(p))
}

/// The text an analysis added, when adding is all it did.
fn inserted(before: &str, after: &str, cursor: usize) -> Option<String> {
    let added = after.len().checked_sub(before.len())?;
    let at = cursor.checked_sub(added)?;
    let same = after.get(..at)? == before.get(..at)? && after.get(cursor..)? == before.get(at..)?;
    same.then(|| after.get(at..cursor).map(str::to_string))
        .flatten()
}

fn engine(sql: SqlDialect) -> DatabaseType {
    match sql {
        SqlDialect::Tsql => DatabaseType::SqlServer,
        SqlDialect::Mysql => DatabaseType::MySql,
        SqlDialect::Sqlite => DatabaseType::Sqlite,
        SqlDialect::Oracle => DatabaseType::Oracle,
        SqlDialect::Bigquery => DatabaseType::BigQuery,
        SqlDialect::Snowflake => DatabaseType::Snowflake,
        SqlDialect::Redshift => DatabaseType::Redshift,
        SqlDialect::Databricks => DatabaseType::Databricks,
        SqlDialect::ClickHouse => DatabaseType::ClickHouse,
        SqlDialect::Postgresql | SqlDialect::AutoDetect => DatabaseType::Postgres,
    }
}
