//! Lint rules KQL010 and up (the table in [`super::diagnostics`] lists them).
//!
//! Each one reports only what the text and the loaded schema settle. None is
//! an error: the service has the last word on what it runs. Advice taken
//! from Microsoft's documentation names its page.

use sqlly_lang::kql::dialect::{Construct, Support};
use sqlly_lang::kql::lexer::TokenKind;
use sqlly_lang::kql::pipeline::StatementKind;

use super::analysis::{
    Env, LetBinding, Parsed, Scope, ScriptAnalysis, StageSpan, StatementSpan, infer_type, unquote,
};
use super::diagnostics::{KqlDiagnostic, KqlEdit, KqlQuickFix, KqlSeverity};
use super::schema::KqlType;
use super::vocabulary::{WORD_OPERATORS, vocabulary};

/// The new functions keep 1,048,576 values.
const KEEPS_128: &str = "the KQL reference lists the old name as deprecated; it also keeps at most 128 values by default";
const OTHER_WEEKS: &str = "the KQL reference lists the old name as deprecated; it also starts week 1 at the first Wednesday of the year, not the first Thursday";
const OTHER_COLUMNS: &str =
    "the KQL reference lists the old name as deprecated; it also gives its columns other names";

/// Function names the reference marks as deprecated aliases, each with the
/// name to use. The third field says how results differ, when they can.
const DEPRECATED: &[(&str, &str, Option<&str>)] = &[
    // `replace_regex` takes the text first: see `renamed`.
    ("replace", "replace_regex", None),
    ("notempty", "isnotempty", None),
    ("notnull", "isnotnull", None),
    ("pack", "bag_pack", None),
    ("pack_dictionary", "bag_pack", None),
    ("totime", "totimespan", None),
    ("any", "take_any", None),
    ("anyif", "take_anyif", None),
    ("parseurl", "parse_url", None),
    ("parseurlquery", "parse_urlquery", None),
    ("columnifexists", "column_ifexists", None),
    ("makeset", "make_set", Some(KEEPS_128)),
    ("makelist", "make_list", Some(KEEPS_128)),
    ("parsejson", "parse_json", None),
    ("toobject", "parse_json", None),
    ("extractall", "extract_all", None),
    ("arraylength", "array_length", None),
    ("argmax", "arg_max", Some(OTHER_COLUMNS)),
    ("argmin", "arg_min", Some(OTHER_COLUMNS)),
    ("weekofyear", "week_of_year", Some(OTHER_WEEKS)),
    ("base64_encodestring", "base64_encode_tostring", None),
    ("base64_decodestring", "base64_decode_tostring", None),
];

const NULL_TYPES: &[&str] = &[
    "bool", "int", "long", "real", "double", "decimal", "datetime", "date", "timespan", "time",
    "guid", "dynamic",
];

/// Options an operator takes as `word=value` before its input.
const OPTIONS: &[&str] = &[
    "kind",
    "withsource",
    "isfuzzy",
    "bagexpansion",
    "with_itemindex",
];

struct Finding<'a> {
    code: &'static str,
    severity: KqlSeverity,
    /// Token range the mark covers, end exclusive.
    tokens: (usize, usize),
    message: String,
    evidence: &'a str,
    fix: Option<KqlQuickFix>,
}

struct Rules<'a, 'e> {
    env: &'a Env<'e>,
    parsed: &'a Parsed,
    analysis: &'a ScriptAnalysis,
    out: &'a mut Vec<KqlDiagnostic>,
}

/// Runs every rule of this module.
pub(super) fn lint(
    env: &Env<'_>,
    parsed: &Parsed,
    analysis: &ScriptAnalysis,
    out: &mut Vec<KqlDiagnostic>,
) {
    let mut rules = Rules {
        env,
        parsed,
        analysis,
        out,
    };
    rules.words();
    rules.statements();
    rules.lets();
    for pipeline in &analysis.pipelines {
        for (stage, next) in pipeline
            .stages
            .iter()
            .zip(pipeline.stages.iter().skip(1).map(Some).chain([None]))
        {
            if stage.index == 0 {
                rules.unscoped_search(stage);
                continue;
            }
            let input = &pipeline.scopes[stage.index];
            rules.sort_and_take(stage, next);
            rules.expressions(stage, input);
        }
    }
}

impl Rules<'_, '_> {
    fn text(&self, i: usize) -> &str {
        self.env.toks.get(i).map_or("", |t| t.text(self.env.text))
    }

    fn kind(&self, i: usize) -> Option<TokenKind> {
        self.env.toks.get(i).map(|t| t.kind)
    }

    fn word(&self, i: usize, word: &str) -> bool {
        self.kind(i) == Some(TokenKind::Ident) && self.text(i).eq_ignore_ascii_case(word)
    }

    fn op(&self, i: usize, op: &str) -> bool {
        self.kind(i) == Some(TokenKind::Op) && self.text(i) == op
    }

    fn report(&mut self, finding: Finding<'_>) {
        let (first, end) = finding.tokens;
        let toks = self.env.toks;
        self.out.push(KqlDiagnostic {
            start: toks[first].start,
            end: toks[end - 1].end,
            severity: finding.severity,
            code: finding.code,
            message: finding.message,
            evidence: finding.evidence.to_string(),
            fix: finding.fix,
        });
    }

    /// An edit that replaces the tokens `[first, end)`.
    fn replace(&self, first: usize, end: usize, text: String) -> KqlEdit {
        KqlEdit {
            start: self.env.toks[first].start,
            end: self.env.toks[end - 1].end,
            text,
        }
    }

    fn source(&self, first: usize, end: usize) -> &str {
        &self.env.text[self.env.toks[first].start..self.env.toks[end - 1].end]
    }

    // -- KQL010 and KQL016: single words ------------------------------------

    fn words(&mut self) {
        for i in 0..self.env.toks.len() {
            if self.kind(i) != Some(TokenKind::Ident) {
                continue;
            }
            let before = i.checked_sub(1).and_then(|k| self.kind(k));
            if before == Some(TokenKind::Pipe) {
                let operator = self.text(i).to_ascii_lowercase();
                if vocabulary().operator(&operator).is_some() {
                    self.unsupported(Construct::Operator, &operator, i);
                }
            } else if i >= 3
                && self.op(i - 1, "=")
                && self.word(i - 2, "kind")
                && self.word(i - 3, "join")
            {
                // Before functions: `kind=leftanti (Other)` looks like a call.
                let kind = self.text(i).to_ascii_lowercase();
                self.unsupported(Construct::JoinKind, &kind, i);
            } else if self.kind(i + 1) == Some(TokenKind::LParen) && before != Some(TokenKind::Dot)
            {
                self.function_word(i);
            }
            if i > 0 && self.word(i - 1, "evaluate") {
                let plugin = self.text(i).to_string();
                self.unsupported(Construct::Plugin, &plugin, i);
            }
        }
    }

    fn function_word(&mut self, i: usize) {
        let name = self.text(i).to_string();
        // The document's or the database's own function of that name wins.
        if self.env.lets.contains_key(&name)
            || self.env.schema.table(&name).is_some_and(|t| t.name == name)
        {
            return;
        }
        // Without a schema a stored function cannot be ruled out.
        if !self.env.schema.is_empty() {
            self.unsupported(Construct::Function, &name, i);
        }
        let Some((_, better, differs)) = DEPRECATED.iter().find(|(old, ..)| *old == name) else {
            return;
        };
        if matches!(name.as_str(), "any" | "anyif") && self.in_graph_stage(i) {
            return;
        }
        self.report(Finding {
            code: "KQL016",
            severity: KqlSeverity::Info,
            tokens: (i, i + 1),
            message: format!("{name}() is an old name for {better}()."),
            evidence: differs
                .unwrap_or("the KQL reference lists the old name as a deprecated alias"),
            fix: self.renamed(i, better).map(|edits| KqlQuickFix {
                title: format!("Use {better}"),
                edits,
                changes_semantics: differs.is_some(),
            }),
        });
    }

    /// Whether the stage around the token at `i` works on a graph, where
    /// `any()` asks about the edges of a path.
    fn in_graph_stage(&self, i: usize) -> bool {
        let mut depth = 0i32;
        for k in (0..i).rev() {
            match self.kind(k) {
                Some(TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace) => depth += 1,
                Some(TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace) => {
                    depth = (depth - 1).max(0);
                }
                Some(TokenKind::Semicolon) if depth == 0 => return false,
                Some(TokenKind::Pipe) if depth == 0 => {
                    return self.text(k + 1).to_ascii_lowercase().starts_with("graph");
                }
                _ => {}
            }
        }
        false
    }

    /// The edits that call `better` instead of the old name at `i`.
    fn renamed(&self, i: usize, better: &str) -> Option<Vec<KqlEdit>> {
        if better != "replace_regex" {
            return Some(vec![self.replace(i, i + 1, better.to_string())]);
        }
        // `replace(regex, rewrite, text)` is `replace_regex(text, regex,
        // rewrite)`.
        let close = self.env.matching_close(i + 1, self.env.toks.len());
        if self.kind(close) != Some(TokenKind::RParen) {
            return None;
        }
        let arguments = super::analysis::items(self.env, i + 2, close);
        let [regex, rewrite, text] = arguments.as_slice() else {
            return None;
        };
        let source = |range: (usize, usize)| self.source(range.0, range.1);
        Some(vec![self.replace(
            i,
            close + 1,
            format!(
                "{better}({}, {}, {})",
                source(text.expr),
                source(regex.expr),
                source(rewrite.expr)
            ),
        )])
    }

    fn unsupported(&mut self, construct: Construct, name: &str, i: usize) {
        let dialect = self.env.schema.dialect;
        let Support::Unsupported { source } = dialect.support(construct, name) else {
            return;
        };
        self.report(Finding {
            code: "KQL010",
            severity: KqlSeverity::Warning,
            tokens: (i, i + 1),
            message: format!("{} does not support {name}.", dialect.label()),
            evidence: source,
            fix: None,
        });
    }

    fn statements(&mut self) {
        let parsed = self.parsed;
        let dialect = self.env.schema.dialect;
        for st in &parsed.statements {
            match st.kind {
                StatementKind::Alias => {
                    self.unsupported(Construct::Statement, "alias", st.first);
                }
                StatementKind::Declare => {
                    self.unsupported(Construct::Statement, "declare", st.first);
                }
                StatementKind::Command => {
                    let Some(dot) =
                        (st.first..st.last).find(|&i| self.kind(i) == Some(TokenKind::Dot))
                    else {
                        continue;
                    };
                    let command = self.source(dot, st.last);
                    if let Support::Unsupported { source } = dialect.command_support(command) {
                        self.report(Finding {
                            code: "KQL010",
                            severity: KqlSeverity::Warning,
                            tokens: (dot, (dot + 2).min(st.last)),
                            message: format!(
                                "{} answers only a few management commands, and this is not one of them.",
                                dialect.label()
                            ),
                            evidence: source,
                            fix: None,
                        });
                    }
                }
                _ => {}
            }
        }
    }

    // -- KQL011, KQL015, KQL018: let ----------------------------------------

    fn lets(&mut self) {
        let parsed = self.parsed;
        let statements = &parsed.statements;
        let runs_something = statements.iter().any(|s| s.kind == StatementKind::Tabular);
        for (n, st) in statements.iter().enumerate() {
            if st.kind != StatementKind::Let {
                continue;
            }
            self.missing_semicolon(st, n + 1 < statements.len());
            let Some((name, after)) = self.env.name_at(st.first + 1, st.last) else {
                continue;
            };
            if !self.op(after, "=") {
                continue;
            }
            let env = self.env;
            let uses = |from: usize, to: usize| {
                (from..to).find(|&i| env.name_at(i, to).is_some_and(|(found, _)| found == name))
            };
            if uses(st.last, self.env.toks.len()).is_none() {
                if runs_something {
                    self.unused_let(st, &name, after);
                }
                continue;
            }
            // Used, but only by a query that no longer sees it.
            let own_end = (n + 1..statements.len())
                .find(|&k| statements[k].query != st.query)
                .map_or(self.env.toks.len(), |k| statements[k].first);
            if own_end < self.env.toks.len()
                && let Some(i) = uses(own_end, self.env.toks.len())
                && !self.rebound(&name, own_end)
                && self.reads_let(i)
            {
                self.report(Finding {
                    code: "KQL018",
                    severity: KqlSeverity::Warning,
                    tokens: (i, i + 1),
                    message: format!("'{name}' was set with let in an earlier query and is not known in this one. Copy the let here."),
                    evidence: "a blank line after a complete query ends it, and each query runs on its own",
                    fix: None,
                });
            }
        }
    }

    /// Whether anything from token `from` on gives `name` a meaning again.
    fn rebound(&self, name: &str, from: usize) -> bool {
        (from..self.env.toks.len()).any(|i| {
            self.env
                .name_at(i, self.env.toks.len())
                .is_some_and(|(found, next)| {
                    found == name && (self.op(next, "=") || self.op(next, ":"))
                })
        })
    }

    /// Whether the name at `i` can only be a `let` name: a plain one, at the
    /// top level of a pipeline whose columns are known and do not have it.
    fn reads_let(&self, i: usize) -> bool {
        if self.kind(i) != Some(TokenKind::Ident)
            || (i > 0 && self.kind(i - 1) == Some(TokenKind::Dot))
        {
            return false;
        }
        let name = self.text(i);
        self.analysis.pipelines.iter().any(|p| {
            p.stages.iter().any(|s| {
                (s.first..s.end).contains(&i)
                    && if s.index == 0 {
                        i == s.first
                    } else {
                        let input = &p.scopes[s.index];
                        input.exact && input.column(name).is_none()
                    }
            })
        })
    }

    fn unused_let(&mut self, st: &StatementSpan, name: &str, after: usize) {
        let text = self.env.text;
        let semicolon = self.kind(st.last) == Some(TokenKind::Semicolon);
        let start = self.env.toks[st.first].start;
        let mut end = self.env.toks[if semicolon { st.last } else { st.last - 1 }].end;
        // Take the line break along when nothing else is on the line.
        let alone = text[..start]
            .rsplit('\n')
            .next()
            .is_none_or(|l| l.trim().is_empty());
        if alone {
            let rest = &text[end..];
            let blank = rest.len() - rest.trim_start_matches([' ', '\t', '\r']).len();
            if rest[blank..].starts_with('\n') {
                end += blank + 1;
            }
        }
        self.report(Finding {
            code: "KQL011",
            severity: KqlSeverity::Info,
            tokens: (st.first + 1, after),
            message: format!("Nothing uses '{name}'."),
            evidence: "the name does not appear after its let",
            fix: Some(KqlQuickFix {
                title: "Remove this let".into(),
                edits: vec![KqlEdit {
                    start,
                    end,
                    text: String::new(),
                }],
                changes_semantics: false,
            }),
        });
    }

    /// KQL015: the statement after a `let` starts on its own line, with no
    /// `;` in between.
    fn missing_semicolon(&mut self, st: &StatementSpan, more: bool) {
        let mut depth = 0i32;
        let mut ends_at = None;
        for i in st.first + 1..st.last {
            match self.env.toks[i].kind {
                TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
                TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => depth -= 1,
                TokenKind::Ident if depth == 0 && self.starts_statement(st, i) => {
                    ends_at = Some(i);
                    break;
                }
                _ => {}
            }
        }
        // A blank line and a new query after it: the parser split them.
        let end = match ends_at {
            Some(i) => i,
            None if more
                && self.kind(st.last) != Some(TokenKind::Semicolon)
                && self.ends_operand(st.last - 1) =>
            {
                st.last
            }
            None => return,
        };
        let at = self.env.toks[end - 1].end;
        self.report(Finding {
            code: "KQL015",
            severity: KqlSeverity::Warning,
            tokens: (end - 1, end),
            message: "A let statement ends with ;, and this one has none.".into(),
            evidence: "https://learn.microsoft.com/en-us/kusto/query/let-statement",
            fix: Some(KqlQuickFix {
                title: "Insert ;".into(),
                edits: vec![KqlEdit {
                    start: at,
                    end: at,
                    text: ";".into(),
                }],
                changes_semantics: false,
            }),
        });
    }

    /// Whether the word at `i` opens a line, follows a complete operand and
    /// is `let` or a known source.
    fn starts_statement(&self, st: &StatementSpan, i: usize) -> bool {
        let toks = self.env.toks;
        if i < st.first + 4 || !self.env.text[toks[i - 1].end..toks[i].start].contains('\n') {
            return false;
        }
        let word = self.text(i);
        self.ends_operand(i - 1)
            && (word == "let"
                || self.env.schema.table(word).is_some_and(|t| t.name == word)
                || matches!(self.env.lets.get(word), Some(LetBinding::Tabular(_))))
    }

    /// Whether an expression can end with the token at `i`. After an operator
    /// (`| union`) or an option (`kind=inner`) more has to follow.
    fn ends_operand(&self, i: usize) -> bool {
        let option = i >= 2
            && self.op(i - 1, "=")
            && (OPTIONS.iter().any(|option| self.word(i - 2, option))
                || (i >= 4
                    && self.kind(i - 3) == Some(TokenKind::Dot)
                    && self.word(i - 4, "hint")));
        if option {
            return false;
        }
        match self.kind(i) {
            Some(
                TokenKind::Number
                | TokenKind::String
                | TokenKind::RParen
                | TokenKind::RBracket
                | TokenKind::RBrace,
            ) => true,
            Some(TokenKind::Ident) => {
                let word = self.text(i).to_ascii_lowercase();
                let alone = ["count", "consume", "getschema", "serialize"].contains(&word.as_str());
                !WORD_OPERATORS.contains(&word.as_str())
                    && !matches!(word.as_str(), "by" | "on" | "with" | "to" | "from" | "of")
                    && (alone || vocabulary().operator(&word).is_none())
            }
            _ => false,
        }
    }

    // -- KQL012, KQL020: sort and take --------------------------------------

    /// `sort by X | take N` is `top N by X`; `take N | sort by X` is not.
    fn sort_and_take(&mut self, stage: &StageSpan, next: Option<&StageSpan>) {
        let Some(next) = next else { return };
        let is_sort = |s: &StageSpan| matches!(s.operator.as_str(), "sort" | "order");
        let is_take = |s: &StageSpan| matches!(s.operator.as_str(), "take" | "limit");
        let (sort, take) = if is_sort(stage) && is_take(next) {
            (stage, next)
        } else if is_take(stage) && is_sort(next) {
            (next, stage)
        } else {
            return;
        };
        // `top` orders by one expression.
        if !self.word(sort.first + 1, "by")
            || sort.first + 2 >= sort.end
            || take.first + 1 >= take.end
            || super::analysis::items(self.env, sort.first + 2, sort.end).len() != 1
        {
            return;
        }
        let top = format!(
            "top {} by {}",
            self.source(take.first + 1, take.end),
            self.source(sort.first + 2, sort.end)
        );
        // Both stages become one, so a comment between them would be lost.
        let gap = &self.env.text[self.env.toks[stage.end - 1].end..self.env.toks[next.first].start];
        let first_rows = std::ptr::eq(sort, stage);
        let fix = (gap.trim() == "|").then(|| KqlQuickFix {
            title: format!("Use {top}"),
            edits: vec![self.replace(stage.first, next.end, top.clone())],
            changes_semantics: !first_rows,
        });
        if first_rows {
            self.report(Finding {
                code: "KQL012",
                severity: KqlSeverity::Info,
                tokens: (next.first, next.end),
                message: "sort followed by take is one operator in KQL: top.".into(),
                evidence: "https://learn.microsoft.com/en-us/kusto/query/top-operator",
                fix,
            });
        } else {
            self.report(Finding {
                code: "KQL020",
                severity: KqlSeverity::Info,
                tokens: (stage.first, stage.end),
                message: "take picks any rows, so sorting them afterwards does not give the first or last ones. Use top for that.".into(),
                evidence: "https://learn.microsoft.com/en-us/kusto/query/take-operator",
                fix,
            });
        }
    }

    // -- KQL013, KQL014, KQL017: expressions --------------------------------

    fn expressions(&mut self, stage: &StageSpan, input: &Scope) {
        let mut i = stage.first + 1;
        while i < stage.end {
            // A subquery has columns of its own.
            if matches!(self.kind(i), Some(TokenKind::LParen | TokenKind::LBrace)) {
                let close = self.env.matching_close(i, stage.end);
                if (i + 1..close).any(|k| self.kind(k) == Some(TokenKind::Pipe)) {
                    i = close + 1;
                    continue;
                }
            }
            if self.op(i, "==") {
                self.compared_to_null(stage, i);
                self.compared_after_folding(stage, i);
            } else if self.op(i, "/") {
                self.integer_division(stage, input, i);
            }
            i += 1;
        }
    }

    /// First token of the operand that ends just before `end`: a name, or a
    /// call. `None` for anything longer, or when more of it comes before.
    fn operand_before(&self, stage: &StageSpan, end: usize) -> Option<usize> {
        let last = end.checked_sub(1)?;
        let first = match self.kind(last)? {
            TokenKind::Ident => last,
            TokenKind::RParen => {
                let mut depth = 0i32;
                let open = (stage.first + 1..=last).rev().find(|&k| {
                    match self.kind(k) {
                        Some(TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace) => {
                            depth += 1;
                        }
                        Some(TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace) => {
                            depth -= 1;
                        }
                        _ => {}
                    }
                    depth == 0
                })?;
                let name = open.checked_sub(1)?;
                let word = self.text(name).to_ascii_lowercase();
                // `and (a)`: the word is an operator, not a function.
                if self.kind(name) != Some(TokenKind::Ident)
                    || WORD_OPERATORS.contains(&word.as_str())
                    || word == "by"
                {
                    return None;
                }
                name
            }
            _ => return None,
        };
        if first <= stage.first {
            return None;
        }
        let before = first - 1;
        let whole = before == stage.first
            || match self.kind(before) {
                Some(TokenKind::LParen | TokenKind::Comma) => true,
                Some(TokenKind::Ident) => ["and", "or", "by", "on"]
                    .iter()
                    .any(|w| self.word(before, w)),
                Some(TokenKind::Op) => self.op(before, "="),
                _ => false,
            };
        whole.then_some(first)
    }

    fn compared_to_null(&mut self, stage: &StageSpan, i: usize) {
        if i + 5 > stage.end
            || !NULL_TYPES.contains(&self.text(i + 1))
            || self.kind(i + 2) != Some(TokenKind::LParen)
            || !self.word(i + 3, "null")
            || self.kind(i + 4) != Some(TokenKind::RParen)
        {
            return;
        }
        let fix = self.operand_before(stage, i).map(|first| KqlQuickFix {
            title: "Use isnull()".into(),
            edits: vec![self.replace(first, i + 5, format!("isnull({})", self.source(first, i)))],
            changes_semantics: true,
        });
        self.report(Finding {
            code: "KQL013",
            severity: KqlSeverity::Warning,
            tokens: (i, i + 5),
            message: "Comparing with null does not find nulls. Use isnull().".into(),
            evidence: "https://learn.microsoft.com/en-us/kusto/query/scalar-data-types/null-values",
            fix,
        });
    }

    /// `tolower(Col) == "lower"`: `=~` compares without folding every value.
    fn compared_after_folding(&mut self, stage: &StageSpan, i: usize) {
        if !self.op(i, "==") || i + 1 >= stage.end || self.kind(i + 1) != Some(TokenKind::String) {
            return;
        }
        let Some(first) = self.operand_before(stage, i) else {
            return;
        };
        let (lower, upper) = (self.word(first, "tolower"), self.word(first, "toupper"));
        if !(lower || upper) || self.kind(first + 1) != Some(TokenKind::LParen) {
            return;
        }
        let value = unquote(self.text(i + 1));
        let folded = if lower {
            value.to_ascii_lowercase()
        } else {
            value.to_ascii_uppercase()
        };
        // Beyond ASCII the two comparisons may not agree.
        if !value.is_ascii() || first + 2 >= i - 1 {
            return;
        }
        let function = self.text(first).to_string();
        if folded != value {
            self.report(Finding {
                code: "KQL014",
                severity: KqlSeverity::Warning,
                tokens: (first, i + 2),
                message: format!(
                    "{function}() never returns this value, so the comparison is never true."
                ),
                evidence: "the value has letters of the other case",
                fix: None,
            });
            return;
        }
        let fix = KqlQuickFix {
            title: "Use =~".into(),
            edits: vec![self.replace(
                first,
                i + 1,
                format!("{} =~", self.source(first + 2, i - 1)),
            )],
            changes_semantics: false,
        };
        self.report(Finding {
            code: "KQL014",
            severity: KqlSeverity::Info,
            tokens: (first, i + 2),
            message: format!(
                "=~ ignores case and is faster than calling {function}() on every row."
            ),
            evidence: "https://learn.microsoft.com/en-us/kusto/query/best-practices",
            fix: Some(fix),
        });
    }

    /// `Failed / Total` over whole numbers drops the fraction. A literal
    /// divisor (`Bytes / 1024`) is left alone: that is often the point.
    fn integer_division(&mut self, stage: &StageSpan, input: &Scope, i: usize) {
        let Some(first) = self.operand_before(stage, i) else {
            return;
        };
        if self.kind(i + 1) != Some(TokenKind::Ident) || i + 1 >= stage.end {
            return;
        }
        let end = if self.kind(i + 2) == Some(TokenKind::LParen) && i + 2 < stage.end {
            self.env.matching_close(i + 2, stage.end) + 1
        } else {
            i + 2
        };
        if end > stage.end
            || (end < stage.end
                && matches!(self.kind(end), Some(TokenKind::Dot | TokenKind::LBracket)))
        {
            return;
        }
        let whole = |s: usize, e: usize| {
            matches!(
                infer_type(self.env, s, e, input),
                KqlType::Long | KqlType::Int
            )
        };
        if !whole(first, i) || !whole(i + 1, end) {
            return;
        }
        let fix = KqlQuickFix {
            title: "Divide as real numbers".into(),
            edits: vec![self.replace(first, i, format!("todouble({})", self.source(first, i)))],
            changes_semantics: true,
        };
        self.report(Finding {
            code: "KQL017",
            severity: KqlSeverity::Info,
            tokens: (first, end),
            message: "Both sides are whole numbers, so the result is one too: 1 / 2 is 0.".into(),
            evidence: "the types of both sides are int or long",
            fix: Some(fix),
        });
    }

    // -- KQL019 -------------------------------------------------------------

    /// `search "x"` and `union *` read every table of the database.
    fn unscoped_search(&mut self, stage: &StageSpan) {
        let next = stage.first + 1;
        let everything = match stage.operator.as_str() {
            "search" => {
                // `search kind=case_sensitive in (T) …`
                !(next..stage.end.min(next + 5)).any(|i| self.word(i, "in"))
            }
            "union" => {
                next < stage.end
                    && self.op(stage.end - 1, "*")
                    && (stage.end - 1 == next || self.kind(stage.end - 2) == Some(TokenKind::Comma))
            }
            _ => false,
        };
        if !everything || next >= stage.end {
            return;
        }
        self.report(Finding {
            code: "KQL019",
            severity: KqlSeverity::Info,
            tokens: (stage.first, stage.first + 1),
            message: format!(
                "This {} reads every table in the database. Name the tables you need.",
                stage.operator
            ),
            evidence: "https://learn.microsoft.com/en-us/kusto/query/best-practices",
            fix: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use sqlly_lang::kql::dialect::KqlDialect;

    use crate::kql::tests::{apply_fix, schema};
    use crate::kql::{KqlDiagnostic, diagnostics};

    fn found(text: &str, code: &str) -> Option<KqlDiagnostic> {
        diagnostics(text, &schema())
            .into_iter()
            .find(|d| d.code == code)
    }

    fn fixed(text: &str, code: &str) -> String {
        apply_fix(
            text,
            &found(text, code).unwrap_or_else(|| panic!("{code}: {text}")),
        )
    }

    fn quiet(code: &str, texts: &[&str]) {
        for text in texts {
            assert_eq!(found(text, code), None, "{text}");
        }
    }

    #[test]
    fn what_the_service_does_not_run_is_flagged_only_there() {
        let marked = |text: &str, dialect: KqlDialect| -> Vec<String> {
            diagnostics(text, &schema().with_dialect(dialect))
                .iter()
                .filter(|d| d.code == "KQL010")
                .map(|d| text[d.start..d.end].to_string())
                .collect()
        };
        let text = "alias database d = cluster('c').database('x');\nStormEvents | evaluate python(typeof(*), '')";
        assert_eq!(
            marked(text, KqlDialect::LogAnalytics),
            ["alias", "cluster", "python"]
        );
        assert!(marked(text, KqlDialect::DataExplorer).is_empty());
        let text = "StormEvents | mv-apply x = EventType on (take 1) | join kind=leftanti (PopulationData) on State";
        assert_eq!(
            marked(text, KqlDialect::ResourceGraph),
            ["mv-apply", "leftanti"]
        );
        assert!(marked("StormEvents | some-new-operator", KqlDialect::ResourceGraph).is_empty());
        assert_eq!(
            marked(".drop table T", KqlDialect::ApplicationInsights),
            [".drop"]
        );
        assert!(marked(".show functions", KqlDialect::ApplicationInsights).is_empty());
        // A function of that name in the script is that function.
        assert!(
            marked(
                "let cluster = (x:string) { print x };\ncluster('a')",
                KqlDialect::LogAnalytics
            )
            .is_empty()
        );
    }

    #[test]
    fn an_unused_let_can_be_removed() {
        assert_eq!(
            fixed("let a = 1;\nlet b = 2;\nStormEvents | take b", "KQL011"),
            "let b = 2;\nStormEvents | take b"
        );
        quiet(
            "KQL011",
            &[
                "let a = 1;",
                "let a = 1; let b = a; StormEvents | take b",
                "let ['a b'] = 1; StormEvents | take ['a b']",
            ],
        );
    }

    #[test]
    fn sort_then_take_becomes_top() {
        assert_eq!(
            fixed(
                "StormEvents\n| sort by StartTime asc nulls last\n| take 5\n| project State",
                "KQL012"
            ),
            "StormEvents\n| top 5 by StartTime asc nulls last\n| project State"
        );
        let backwards = found("StormEvents | take 5 | sort by StartTime", "KQL020").unwrap();
        assert!(backwards.fix.unwrap().changes_semantics);
        quiet(
            "KQL012",
            &[
                "StormEvents | sort by State, StartTime | take 5",
                "StormEvents | sort by State | where State != '' | take 5",
            ],
        );
        // The comment stays, so only the advice is given.
        let commented = found("StormEvents | sort by State // why\n| take 5", "KQL012").unwrap();
        assert!(commented.fix.is_none());
    }

    #[test]
    fn null_comparisons_name_the_function_to_use() {
        assert_eq!(
            fixed(
                "StormEvents | where State != '' and DamageProperty == long(null)",
                "KQL013"
            ),
            "StormEvents | where State != '' and isnull(DamageProperty)"
        );
        let sum = found(
            "StormEvents | where DamageCrops + 1 == long(null)",
            "KQL013",
        );
        assert!(sum.unwrap().fix.is_none());
        // A live cluster keeps every value that is not null for `!=`.
        quiet(
            "KQL013",
            &[
                "StormEvents | extend x = long(null)",
                "StormEvents | where DamageCrops != long(null)",
            ],
        );
    }

    #[test]
    fn folding_a_column_to_compare_it_becomes_a_caseless_compare() {
        assert_eq!(
            fixed("StormEvents | where tolower(State) == 'texas'", "KQL014"),
            "StormEvents | where State =~ 'texas'"
        );
        let never = found("StormEvents | where tolower(State) == 'Texas'", "KQL014").unwrap();
        assert!(never.message.contains("never"));
        assert!(!never.message.contains("Texas"));
        quiet(
            "KQL014",
            &["StormEvents | where tolower(State) == EventType"],
        );
    }

    #[test]
    fn a_let_without_its_semicolon_gets_one() {
        assert_eq!(
            fixed("let n = 5\nStormEvents | take n", "KQL015"),
            "let n = 5;\nStormEvents | take n"
        );
        assert_eq!(
            fixed("let n = 5\n\nStormEvents | take n", "KQL015"),
            "let n = 5;\n\nStormEvents | take n"
        );
        quiet(
            "KQL015",
            &[
                "let n =\nStormEvents\n| take 5;\nn",
                "let n = StormEvents\n| where State == 'x' and\nState != 'y';\nn",
                "let n = 5",
                // More of the same expression follows.
                "let n = StormEvents | union\nPopulationData;\nn",
                "let n = StormEvents | union\n\nPopulationData;\nn",
                "let n = union isfuzzy=true\nStormEvents, PopulationData;\nn",
                "let n = StormEvents | join kind=inner\nPopulationData on State;\nn",
                "let n = StormEvents | join hint.strategy=broadcast\nPopulationData on State;\nn",
            ],
        );
        assert_eq!(
            fixed("let n = StormEvents | count\nStormEvents", "KQL015"),
            "let n = StormEvents | count;\nStormEvents"
        );
    }

    #[test]
    fn old_function_names_are_replaced() {
        assert_eq!(
            fixed("StormEvents | summarize makeset(State)", "KQL016"),
            "StormEvents | summarize make_set(State)"
        );
        // The new function takes the text first.
        assert_eq!(
            fixed(
                "StormEvents | extend a = replace('A(.)', @'\\1', strcat(State, 'x'))",
                "KQL016"
            ),
            "StormEvents | extend a = replace_regex(strcat(State, 'x'), 'A(.)', @'\\1')"
        );
        quiet(
            "KQL016",
            &[
                "let pack = (a:long) { a };\nprint pack(1)",
                "print a.pack(1)",
                // Not the aggregation: `any` over the edges of a path.
                "G | graph-match (a)-[e*1..3]->(b) where any(e, w > 1) project a.x",
            ],
        );
        assert!(found("G | graph-to-table nodes | summarize any(x)", "KQL016").is_some());
        // Only a pure alias can be swapped without a word about results.
        for (old, changes) in [
            ("makeset(State)", true),
            ("argmax(StartTime, State)", true),
            ("any(State)", false),
        ] {
            let text = format!("StormEvents | summarize {old}");
            let fix = found(&text, "KQL016").unwrap().fix.unwrap();
            assert_eq!(fix.changes_semantics, changes, "{old}");
        }
        let week = found("StormEvents | extend w = weekofyear(StartTime)", "KQL016").unwrap();
        assert!(week.fix.unwrap().changes_semantics);
        assert!(week.evidence.contains("week 1"));
    }

    #[test]
    fn whole_number_ratios_are_pointed_out() {
        assert_eq!(
            fixed(
                "StormEvents | summarize r = countif(State == 'x') / count()",
                "KQL017"
            ),
            "StormEvents | summarize r = todouble(countif(State == 'x')) / count()"
        );
        quiet(
            "KQL017",
            &[
                "StormEvents | extend r = DamageProperty / 1024",
                "StormEvents | extend r = 100.0 * DamageProperty / DamageCrops",
                "StormEvents | extend r = todouble(DamageProperty) / DamageCrops",
                "AppLogs | extend r = DurationMs / DurationMs",
            ],
        );
    }

    #[test]
    fn a_let_does_not_reach_the_next_query() {
        let text = "let n = 5;\nStormEvents | take n\n\nPopulationData | take n";
        let d = found(text, "KQL018").unwrap();
        assert_eq!(d.start, text.rfind('n').unwrap());
        quiet(
            "KQL018",
            &[
                "let n = 5;\n\nStormEvents | take n",
                "let n = 5;\nStormEvents | take n\n\nlet n = 6;\nPopulationData | take n",
            ],
        );
    }

    #[test]
    fn reading_every_table_is_pointed_out() {
        assert!(found("search 'hail'", "KQL019").is_some());
        assert!(found("union * | count", "KQL019").is_some());
        quiet(
            "KQL019",
            &[
                "search in (StormEvents) 'hail'",
                "union StormEvents, PopulationData | count",
            ],
        );
    }
}
