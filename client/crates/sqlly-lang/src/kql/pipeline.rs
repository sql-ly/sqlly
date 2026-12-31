//! Statement and pipeline structure of a KQL script: `;`-separated statements
//! (`let`, `set`, `declare`, management commands, tabular expressions) and the
//! top-level `|` stages of each tabular expression. Nested pipes inside
//! parentheses, brackets and braces (`join (T | where …)`, `union`, `fork`,
//! function bodies) belong to their enclosing stage.

use super::directives;
use super::lexer::{Token, TokenKind, lex};
use super::queries::{query_range_at, query_ranges};
use super::request::is_tsql;
use super::tokens::Depth;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatementKind {
    Let,
    Set,
    Declare,
    Alias,
    Restrict,
    Pattern,
    /// A management command (`.show`, `.create`, `.ingest`, …).
    Command,
    /// A tabular expression statement: the thing that returns rows.
    Tabular,
}

impl StatementKind {
    /// Statements that only declare context for the tabular statements after
    /// them and are therefore replayed ahead of a debugger prefix.
    pub fn is_prelude(self) -> bool {
        matches!(
            self,
            StatementKind::Let
                | StatementKind::Set
                | StatementKind::Declare
                | StatementKind::Alias
                | StatementKind::Restrict
                | StatementKind::Pattern
        )
    }
}

/// Broad family of a pipeline stage, used for badges and run rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageKind {
    Source,
    Filter,
    Project,
    Aggregate,
    Join,
    Union,
    Sort,
    Limit,
    Expand,
    Plugin,
    Render,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage {
    /// Position in the pipeline, 0 for the source.
    pub index: usize,
    /// Byte range of the stage text, excluding the leading `|` and the
    /// surrounding whitespace.
    pub start: usize,
    pub end: usize,
    /// Lower-cased operator word (`where`, `summarize`, `project-away`). For
    /// the source stage this is the first word of the source expression.
    pub operator: String,
    pub kind: StageKind,
}

impl Stage {
    pub fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    pub kind: StatementKind,
    /// Byte range of the statement text without the trailing `;`.
    pub start: usize,
    pub end: usize,
    /// Pipeline stages; empty for non-tabular statements.
    pub stages: Vec<Stage>,
}

impl Statement {
    pub fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.start..self.end]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Script {
    pub statements: Vec<Statement>,
}

impl Script {
    /// The tabular statement containing `offset`, else the last tabular
    /// statement that starts before it, else the last tabular statement.
    pub fn tabular_at(&self, offset: usize) -> Option<(usize, &Statement)> {
        let tabular = || {
            self.statements
                .iter()
                .enumerate()
                .filter(|(_, s)| s.kind == StatementKind::Tabular)
        };
        tabular()
            .find(|(_, s)| s.start <= offset && offset <= s.end)
            .or_else(|| tabular().rfind(|(_, s)| s.start <= offset))
            .or_else(|| tabular().next_back())
    }

    /// True when any statement is a management command.
    pub fn has_command(&self) -> bool {
        self.statements
            .iter()
            .any(|s| s.kind == StatementKind::Command)
    }
}

/// True when the script's first statement is a management command, which the
/// editor shows in command mode (distinct risk color) and the engine sends to
/// the management endpoint. Reads the text as the service will: `-- sqlly`
/// directive lines are comments and invisible characters are whitespace.
pub fn is_management_command(src: &str) -> bool {
    let src = &*directives::normalize(src);
    let tokens = lex(src);
    let Some(first) = tokens.iter().position(|t| !t.kind.is_trivia()) else {
        return false;
    };
    let end = tokens[first..]
        .iter()
        .position(|t| t.kind == TokenKind::Semicolon)
        .map_or(tokens.len(), |i| first + i);
    head_is_command(&tokens[first..end])
}

/// Whether a statement whose significant tokens start at `tokens[0]` is a
/// management command: it starts with `.`, or with stray operator / unknown
/// tokens followed by a `.` and a word. The second form is not valid KQL, so
/// reading it as a command fails closed: the safety policy judges the verb
/// instead of waving the statement through as a read.
fn head_is_command(tokens: &[Token]) -> bool {
    let mut significant = tokens.iter().filter(|t| !t.kind.is_trivia());
    let mut stray = false;
    loop {
        match significant.next().map(|t| t.kind) {
            Some(TokenKind::Dot) => {
                return !stray
                    || significant
                        .next()
                        .is_some_and(|t| t.kind == TokenKind::Ident);
            }
            Some(TokenKind::Op | TokenKind::Unknown) => stray = true,
            _ => return false,
        }
    }
}

/// Statements of the one query [`query_range_at`] finds at `offset`, with
/// offsets into `src`. Whatever reads or edits "the query under the caret"
/// uses this: [`parse_script`] does not know that a blank line ends a query.
pub fn script_at(src: &str, offset: usize) -> Script {
    script_tokens_at(src, offset).0
}

/// [`script_at`] plus the tokens of that query, at `src`'s offsets.
pub(crate) fn script_tokens_at(src: &str, offset: usize) -> (Script, Vec<Token>) {
    match query_range_at(src, offset) {
        Some(range) => query_script(src, range),
        None => (
            Script {
                statements: Vec::new(),
            },
            Vec::new(),
        ),
    }
}

/// Statements of every query of `src`, in order: [`parse_script`], with a
/// new statement where a new query starts as well.
pub fn parse_queries(src: &str) -> Script {
    Script {
        statements: query_ranges(src)
            .into_iter()
            .flat_map(|range| query_script(src, range).0.statements)
            .collect(),
    }
}

/// A T-SQL query and a management command are one statement without stages:
/// their text has no pipeline that could be read as KQL.
fn query_script(src: &str, (start, end): (usize, usize)) -> (Script, Vec<Token>) {
    let text = &src[start..end];
    let whole = |kind| {
        let statement = Statement {
            kind,
            start,
            end,
            stages: Vec::new(),
        };
        (
            Script {
                statements: vec![statement],
            },
            Vec::new(),
        )
    };
    if is_management_command(text) {
        return whole(StatementKind::Command);
    }
    if is_tsql(text) {
        return whole(StatementKind::Tabular);
    }
    let (mut script, mut tokens) = parse_script_tokens(text);
    for t in &mut tokens {
        t.start += start;
        t.end += start;
    }
    for statement in &mut script.statements {
        statement.start += start;
        statement.end += start;
        for stage in &mut statement.stages {
            stage.start += start;
            stage.end += start;
        }
    }
    (script, tokens)
}

/// Statements of `src`. Offsets are into `src` itself: the text is read
/// through [`directives::normalize`], which keeps every byte position.
pub fn parse_script(src: &str) -> Script {
    parse_script_tokens(src).0
}

/// [`parse_script`] plus the tokens it lexed (of the normalized text, at
/// `src`'s offsets), so a caller that needs both lexes once.
pub(crate) fn parse_script_tokens(src: &str) -> (Script, Vec<Token>) {
    let src = &*directives::normalize(src);
    let tokens = lex(src);
    let mut statements = Vec::new();
    let mut depth = Depth::default();
    let mut stmt_begin = 0usize; // token index
    for (i, tok) in tokens.iter().enumerate() {
        if depth.step(tok.kind) {
            continue;
        }
        if tok.kind == TokenKind::Semicolon && depth.is_top() {
            if let Some(s) = build_statement(src, &tokens[stmt_begin..i]) {
                statements.push(s);
            }
            stmt_begin = i + 1;
        }
    }
    if let Some(s) = build_statement(src, &tokens[stmt_begin..]) {
        statements.push(s);
    }
    (Script { statements }, tokens)
}

fn significant_bounds(tokens: &[Token]) -> Option<(usize, usize)> {
    let first = tokens.iter().position(|t| !t.kind.is_trivia())?;
    let last = tokens.iter().rposition(|t| !t.kind.is_trivia())?;
    Some((first, last))
}

fn build_statement(src: &str, tokens: &[Token]) -> Option<Statement> {
    let (first, last) = significant_bounds(tokens)?;
    let head = &tokens[first];
    let kind = if head_is_command(&tokens[first..]) {
        StatementKind::Command
    } else if head.kind == TokenKind::Ident {
        let word = head.text(src).to_ascii_lowercase();
        // `let`/`set` etc. must be followed by a name to be a declaration;
        // a table literally called `set` is still tabular.
        let mut after = tokens[first + 1..].iter().filter(|t| !t.kind.is_trivia());
        let next = after.next().map(|t| t.kind);
        let next_is_ident = next == Some(TokenKind::Ident);
        // `let ['max rows'] = 5`
        let next_is_quoted_name = next == Some(TokenKind::LBracket)
            && after.next().is_some_and(|t| t.kind == TokenKind::String);
        match word.as_str() {
            "let" if next_is_ident || next_is_quoted_name => StatementKind::Let,
            "set" if next_is_ident => StatementKind::Set,
            "declare" if next_is_ident => StatementKind::Declare,
            "alias" if next_is_ident => StatementKind::Alias,
            "restrict" if next_is_ident => StatementKind::Restrict,
            "pattern" if next_is_ident => StatementKind::Pattern,
            _ => StatementKind::Tabular,
        }
    } else {
        StatementKind::Tabular
    };
    let body = &tokens[first..=last];
    let stages = if kind == StatementKind::Tabular {
        split_stages(src, body)
    } else {
        Vec::new()
    };
    Some(Statement {
        kind,
        start: tokens[first].start,
        end: tokens[last].end,
        stages,
    })
}

fn split_stages(src: &str, tokens: &[Token]) -> Vec<Stage> {
    let mut stages = Vec::new();
    let mut depth = Depth::default();
    let mut begin = 0usize;
    let push = |range: &[Token], stages: &mut Vec<Stage>| {
        let Some((f, l)) = significant_bounds(range) else {
            return;
        };
        let index = stages.len();
        let operator = range[f].text(src).to_ascii_lowercase();
        let operator = if range[f].kind == TokenKind::Ident {
            operator
        } else {
            String::new()
        };
        let kind = if index == 0 {
            StageKind::Source
        } else {
            stage_kind(&operator)
        };
        stages.push(Stage {
            index,
            start: range[f].start,
            end: range[l].end,
            operator,
            kind,
        });
    };
    for (i, tok) in tokens.iter().enumerate() {
        if depth.step(tok.kind) {
            continue;
        }
        if tok.kind == TokenKind::Pipe && depth.is_top() {
            push(&tokens[begin..i], &mut stages);
            begin = i + 1;
        }
    }
    push(&tokens[begin..], &mut stages);
    stages
}

pub fn stage_kind(operator: &str) -> StageKind {
    match operator {
        "where" | "filter" | "search" | "parse-where" => StageKind::Filter,
        "project" | "project-away" | "project-keep" | "project-rename" | "project-reorder"
        | "project-smart" | "extend" | "parse" | "parse-kv" | "serialize" | "as" => {
            StageKind::Project
        }
        "summarize" | "count" | "distinct" | "make-series" | "top-nested" | "top-hitters"
        | "reduce" => StageKind::Aggregate,
        "join" | "lookup" => StageKind::Join,
        "union" => StageKind::Union,
        "sort" | "order" | "top" => StageKind::Sort,
        "take" | "limit" | "sample" | "sample-distinct" => StageKind::Limit,
        "mv-expand" | "mv-apply" => StageKind::Expand,
        "evaluate" | "invoke" => StageKind::Plugin,
        "render" => StageKind::Render,
        _ => StageKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_example_has_five_stages() {
        let src = "Events\n| where Timestamp > ago(7d)\n| where Severity == \"Error\"\n| summarize count() by Service\n| top 10 by count_";
        let script = parse_script(src);
        assert_eq!(script.statements.len(), 1);
        let st = &script.statements[0];
        assert_eq!(st.kind, StatementKind::Tabular);
        let ops: Vec<_> = st.stages.iter().map(|s| s.operator.as_str()).collect();
        assert_eq!(ops, ["events", "where", "where", "summarize", "top"]);
        assert_eq!(st.stages[1].text(src), "where Timestamp > ago(7d)");
        assert_eq!(st.stages[4].kind, StageKind::Sort);
    }

    #[test]
    fn nested_pipes_stay_in_their_stage() {
        let src = "T | join kind=leftouter (U | where a == 'x|y' | project k) on k | union (V | take 1), W";
        let st = &parse_script(src).statements[0];
        assert_eq!(st.stages.len(), 3);
        assert_eq!(st.stages[1].kind, StageKind::Join);
        assert_eq!(st.stages[2].kind, StageKind::Union);
    }

    #[test]
    fn a_let_may_bind_a_quoted_name() {
        let kinds = |src: &str| -> Vec<StatementKind> {
            parse_script(src)
                .statements
                .iter()
                .map(|s| s.kind)
                .collect()
        };
        assert_eq!(
            kinds("let ['max rows'] = 5; T | take ['max rows']"),
            [StatementKind::Let, StatementKind::Tabular]
        );
        // A table called `let`, indexed by something else.
        assert_eq!(kinds("let [0]"), [StatementKind::Tabular]);
    }

    #[test]
    fn lets_sets_and_batches() {
        let src = "set notruncation;\nlet threshold = 5;\nlet f = (n:int) { T | take n; };\nT | where x > threshold;\nU | count";
        let script = parse_script(src);
        let kinds: Vec<_> = script.statements.iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            [
                StatementKind::Set,
                StatementKind::Let,
                StatementKind::Let,
                StatementKind::Tabular,
                StatementKind::Tabular
            ]
        );
        let cursor = src.find("U |").unwrap() + 2;
        let (idx, st) = script.tabular_at(cursor).unwrap();
        assert_eq!(idx, 4);
        assert_eq!(st.stages[0].operator, "u");
        let (idx, _) = script.tabular_at(0).unwrap();
        assert_eq!(
            idx, 4,
            "before any tabular statement falls back to the last"
        );
    }

    #[test]
    fn commands_and_comments() {
        assert!(is_management_command("  // note\n.show tables"));
        assert!(!is_management_command("T | take 1"));
        let src = "// leading | comment\nT // trailing | comment\n| take 5 // done";
        let st = &parse_script(src).statements[0];
        assert_eq!(st.stages.len(), 2);
        assert_eq!(st.stages[0].text(src), "T");
        assert_eq!(
            st.stages[1].text(src),
            "take 5",
            "trailing comments are trivia"
        );
    }

    #[test]
    fn a_directive_line_does_not_hide_a_command() {
        for src in [
            "-- sqlly grid: lock\n.drop table T",
            "  -- SQLLY grid: lock\r\n// note\n.drop table T",
            "\u{FEFF}.drop table T",
            "\u{200B}\u{2060}.drop table T",
            "- .drop table T",
            "-- .drop table T",
            "\u{1}.drop table T",
        ] {
            assert!(is_management_command(src), "{src:?}");
            let script = parse_script(src);
            assert_eq!(script.statements.len(), 1, "{src:?}");
            assert_eq!(script.statements[0].kind, StatementKind::Command, "{src:?}");
            assert!(script.statements[0].stages.is_empty());
        }
        // Later statements are judged the same way.
        let script = parse_script("T | take 1;\n-- sqlly grid: lock\n.drop table T");
        assert_eq!(script.statements[1].kind, StatementKind::Command);
        assert!(script.has_command());
    }

    #[test]
    fn stray_tokens_without_a_command_stay_tabular() {
        for src in ["-x | take 1", "- .5 | take 1", "(T | take 1)", "T.x", "-."] {
            assert!(!is_management_command(src), "{src:?}");
            let script = parse_script(src);
            assert_eq!(script.statements[0].kind, StatementKind::Tabular, "{src:?}");
        }
    }

    #[test]
    fn a_directive_inside_a_string_is_not_rewritten_into_a_comment() {
        let src = "print s = ```\n-- sqlly grid: lock\n``` | take 1";
        let st = &parse_script(src).statements[0];
        assert_eq!(st.kind, StatementKind::Tabular);
        assert_eq!(st.stages.len(), 2);
    }

    #[test]
    fn a_blank_line_ends_the_query_under_the_caret() {
        let src = "let n = 1;\nT | take n\n\nU | take 5\n\n--\nselect a | b\n\n.show tables";
        let at = |needle: &str| {
            script_at(src, src.find(needle).unwrap())
                .statements
                .iter()
                .map(|s| (s.kind, s.text(src), s.stages.len()))
                .collect::<Vec<_>>()
        };
        use StatementKind::*;
        assert_eq!(
            at("take n"),
            [(Let, "let n = 1", 0), (Tabular, "T | take n", 2)]
        );
        assert_eq!(at("take 5"), [(Tabular, "U | take 5", 2)]);
        assert_eq!(at("select"), [(Tabular, "--\nselect a | b", 0)]);
        assert_eq!(at(".show"), [(Command, ".show tables", 0)]);
        assert_eq!(parse_queries(src).statements.len(), 5);
        assert!(script_at("// nothing", 0).statements.is_empty());
    }

    #[test]
    fn empty_and_trailing_semicolons() {
        assert!(parse_script("  ;; // x\n").statements.is_empty());
        assert_eq!(parse_script("T | take 1;").statements.len(), 1);
    }

    #[test]
    fn table_named_like_keyword_is_tabular() {
        let st = &parse_script("set | take 1").statements[0];
        assert_eq!(st.kind, StatementKind::Tabular);
    }
}
