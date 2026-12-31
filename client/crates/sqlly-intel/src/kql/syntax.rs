//! Syntax highlighting for KQL, one line at a time, in the editor's existing
//! roles. The editor shapes lines independently, so the only state carried
//! across a line break is whether the line starts inside a multi-line
//! ```` ``` ```` or `~~~` string ([`KqlLineState`]); [`line_states`] computes
//! it for every line in one pass, like the SQL highlighter's
//! `comment_states`.
//!
//! Tokens come from `sqlly_lang::kql::lexer`, so a `|` inside a string or a
//! bracketed name never looks like a pipe, `!has` is one operator, and
//! `project-away` is one operator word.

use sqlly_lang::kql::lexer::{TokenKind, lex};

use super::vocabulary::{RENDER_CHARTS, vocabulary};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KqlTokenKind {
    /// A tabular operator after a pipe, or a statement word (`let`, `set`).
    Operator,
    /// Other syntax words: `by`, `on`, `and`, `has`, join kinds, chart types.
    Keyword,
    Function,
    /// A type name (`string`, `datetime` in `typeof(…)` or a column list).
    Type,
    String,
    Number,
    Comment,
    /// `true`, `false`, `null`.
    Constant,
    /// The `.show` / `.create` words of a management command.
    Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KqlToken {
    /// Byte offset in the line, inclusive.
    pub start: usize,
    /// Byte offset in the line, exclusive.
    pub end: usize,
    pub kind: KqlTokenKind,
}

/// Lexer state at a line boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct KqlLineState {
    /// Inside a multi-line string opened by this fence (`` ` `` or `~`).
    pub fence: Option<u8>,
}

const KEYWORDS: &[&str] = &[
    "by",
    "on",
    "with",
    "and",
    "or",
    "not",
    "in",
    "in~",
    "has",
    "has_cs",
    "hasprefix",
    "hasprefix_cs",
    "hassuffix",
    "hassuffix_cs",
    "has_any",
    "has_all",
    "contains",
    "contains_cs",
    "startswith",
    "startswith_cs",
    "endswith",
    "endswith_cs",
    "matches",
    "regex",
    "between",
    "asc",
    "desc",
    "nulls",
    "first",
    "last",
    "kind",
    "of",
    "to",
    "from",
    "step",
    "typeof",
    "limit",
    "default",
    "withsource",
    "isfuzzy",
    "bagexpansion",
    "with_itemindex",
    "inner",
    "innerunique",
    "leftouter",
    "rightouter",
    "fullouter",
    "leftanti",
    "rightanti",
    "leftsemi",
    "rightsemi",
    "leftantisemi",
    "rightantisemi",
    "outer",
    "$left",
    "$right",
    "hint",
    "like",
];

const STATEMENT_WORDS: &[&str] = &[
    "let",
    "set",
    "declare",
    "alias",
    "restrict",
    "pattern",
    "query_parameters",
];

const TYPES: &[&str] = &[
    "string", "long", "int", "real", "double", "decimal", "bool", "boolean", "datetime", "date",
    "timespan", "time", "guid", "dynamic",
];

/// Classifies one line that starts in `entry`, returning its tokens and the
/// state the next line starts in.
pub fn classify_line(line: &str, entry: KqlLineState) -> (Vec<KqlToken>, KqlLineState) {
    let masked = super::mask_sqlly_directives(line);
    let line = &*masked;
    let mut tokens = Vec::new();
    let mut offset = 0usize;
    if let Some(fence) = entry.fence {
        let marker = [fence; 3];
        let marker = std::str::from_utf8(&marker).unwrap_or("```");
        match line.find(marker) {
            Some(at) => {
                offset = at + 3;
                if offset > 0 {
                    tokens.push(KqlToken {
                        start: 0,
                        end: offset,
                        kind: KqlTokenKind::String,
                    });
                }
            }
            None => {
                if !line.is_empty() {
                    tokens.push(KqlToken {
                        start: 0,
                        end: line.len(),
                        kind: KqlTokenKind::String,
                    });
                }
                return (tokens, entry);
            }
        }
    }
    let rest = &line[offset..];
    let lexed = lex(rest);
    let mut exit = KqlLineState::default();
    let vocab = vocabulary();
    let significant: Vec<usize> = (0..lexed.len())
        .filter(|&i| !lexed[i].kind.is_trivia())
        .collect();
    for (k, &i) in significant.iter().enumerate() {
        let t = &lexed[i];
        let text = t.text(rest);
        let prev = k.checked_sub(1).map(|p| &lexed[significant[p]]);
        let next = significant.get(k + 1).map(|&n| &lexed[n]);
        let kind = match t.kind {
            TokenKind::String => Some(KqlTokenKind::String),
            TokenKind::Number => Some(KqlTokenKind::Number),
            TokenKind::Unknown => {
                if let Some(fence) = open_fence(text) {
                    // An unterminated fence runs into the next line.
                    exit.fence = Some(fence);
                    Some(KqlTokenKind::String)
                } else if text.starts_with(['"', '\'', '@', 'h', 'H']) && text.len() > 1 {
                    Some(KqlTokenKind::String)
                } else {
                    None
                }
            }
            TokenKind::Op => {
                // `!has`, `!contains`: word operators.
                (text.starts_with('!') && text[1..].chars().next().is_some_and(char::is_alphabetic))
                    .then_some(KqlTokenKind::Keyword)
            }
            TokenKind::Dot => None,
            TokenKind::Ident => {
                let lower = text.to_ascii_lowercase();
                let after_pipe = prev.is_none_or(|p| p.kind == TokenKind::Pipe);
                let after_dot_command =
                    prev.is_some_and(|p| p.kind == TokenKind::Dot && p.start == 0 && k == 1);
                let called = next.is_some_and(|n| n.kind == TokenKind::LParen);
                if after_dot_command {
                    Some(KqlTokenKind::Command)
                } else if (after_pipe && vocab.operator(&lower).is_some())
                    || (prev.is_none() && STATEMENT_WORDS.contains(&lower.as_str()))
                {
                    Some(KqlTokenKind::Operator)
                } else if matches!(lower.as_str(), "true" | "false" | "null") {
                    Some(KqlTokenKind::Constant)
                } else if called && TYPES.contains(&lower.as_str()) {
                    // datetime(…), dynamic(…) literals
                    Some(KqlTokenKind::Type)
                } else if called
                    && (vocab.function(text).is_some()
                        || matches!(
                            lower.as_str(),
                            "cluster"
                                | "database"
                                | "toscalar"
                                | "materialize"
                                | "datatable"
                                | "externaldata"
                        ))
                {
                    Some(KqlTokenKind::Function)
                } else if TYPES.contains(&lower.as_str())
                    && (prev.is_some_and(|p| p.kind == TokenKind::Op && p.text(rest) == ":")
                        || (prev.is_some_and(|p| p.kind == TokenKind::LParen)
                            && k >= 2
                            && lexed[significant[k - 2]]
                                .text(rest)
                                .eq_ignore_ascii_case("typeof")))
                {
                    Some(KqlTokenKind::Type)
                } else if KEYWORDS.contains(&lower.as_str())
                    || (prev.is_some_and(|p| {
                        p.kind == TokenKind::Ident && p.text(rest).eq_ignore_ascii_case("render")
                    }) && RENDER_CHARTS
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(text)))
                {
                    Some(KqlTokenKind::Keyword)
                } else {
                    None
                }
            }
            _ => None,
        };
        if let Some(kind) = kind {
            tokens.push(KqlToken {
                start: offset + t.start,
                end: offset + t.end,
                kind,
            });
        }
    }
    // Comments are trivia in the lexer; paint them too.
    for t in lexed.iter().filter(|t| t.kind == TokenKind::Comment) {
        tokens.push(KqlToken {
            start: offset + t.start,
            end: offset + t.end,
            kind: KqlTokenKind::Comment,
        });
    }
    // A management command's leading `.` paints with its word.
    if let (Some(&first), Some(&second)) = (significant.first(), significant.get(1))
        && lexed[first].kind == TokenKind::Dot
        && lexed[second].kind == TokenKind::Ident
        && lexed[first].end == lexed[second].start
        && entry.fence.is_none()
    {
        // `.create-or-alter` is one word: its parts touch.
        let mut end = lexed[second].end;
        for t in significant[2..].iter().map(|&i| &lexed[i]) {
            let part = t.kind == TokenKind::Ident || t.text(rest) == "-";
            if t.start != end || !part {
                break;
            }
            end = t.end;
        }
        tokens.retain(|t| !(offset + lexed[second].start..offset + end).contains(&t.start));
        tokens.push(KqlToken {
            start: offset + lexed[first].start,
            end: offset + end,
            kind: KqlTokenKind::Command,
        });
    }
    tokens.sort_by_key(|t| t.start);
    (tokens, exit)
}

/// The state each line of `text` starts in, one entry per line (the first is
/// always the default).
pub fn line_states(text: &str) -> Vec<KqlLineState> {
    let mut states = Vec::with_capacity(text.bytes().filter(|b| *b == b'\n').count() + 1);
    let mut state = KqlLineState::default();
    for line in text.split('\n') {
        states.push(state);
        state = next_state(&super::mask_sqlly_directives(line), state);
    }
    states
}

/// The fence byte of a multi-line string that `text` opens, past its prefix.
fn open_fence(text: &str) -> Option<u8> {
    let text = text.trim_start_matches(['h', 'H', '@']);
    (text.starts_with("```") || text.starts_with("~~~")).then(|| text.as_bytes()[0])
}

/// The state after `line`, without classifying it.
fn next_state(line: &str, entry: KqlLineState) -> KqlLineState {
    let mut rest = line;
    if let Some(fence) = entry.fence {
        let marker = std::str::from_utf8(&[fence; 3])
            .map(str::to_string)
            .unwrap_or_default();
        match rest.find(&marker) {
            Some(at) => rest = &rest[at + 3..],
            None => return entry,
        }
    }
    let mut exit = KqlLineState::default();
    for t in lex(rest) {
        if t.kind == TokenKind::Unknown
            && let Some(fence) = open_fence(t.text(rest))
        {
            exit.fence = Some(fence);
        }
    }
    exit
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kinds(line: &str) -> Vec<(String, KqlTokenKind)> {
        classify_line(line, KqlLineState::default())
            .0
            .into_iter()
            .map(|t| (line[t.start..t.end].to_string(), t.kind))
            .collect()
    }

    fn kind_of(line: &str, word: &str) -> Option<KqlTokenKind> {
        kinds(line)
            .into_iter()
            .find(|(w, _)| w == word)
            .map(|(_, k)| k)
    }

    #[test]
    fn a_pipeline_line_paints_operators_functions_and_literals() {
        let line =
            "T | where Timestamp > ago(7d) and Name has \"x|y\" | project-away Secret // done";
        assert_eq!(kind_of(line, "where"), Some(KqlTokenKind::Operator));
        assert_eq!(kind_of(line, "ago"), Some(KqlTokenKind::Function));
        assert_eq!(kind_of(line, "7d"), Some(KqlTokenKind::Number));
        assert_eq!(kind_of(line, "and"), Some(KqlTokenKind::Keyword));
        assert_eq!(kind_of(line, "has"), Some(KqlTokenKind::Keyword));
        assert_eq!(kind_of(line, "\"x|y\""), Some(KqlTokenKind::String));
        assert_eq!(kind_of(line, "project-away"), Some(KqlTokenKind::Operator));
        assert_eq!(kind_of(line, "// done"), Some(KqlTokenKind::Comment));
        assert_eq!(kind_of(line, "Timestamp"), None);
        assert_eq!(kind_of(line, "T"), None);
    }

    #[test]
    fn tricky_lexing() {
        assert_eq!(
            kind_of("T | where a !has 'x'", "!has"),
            Some(KqlTokenKind::Keyword)
        );
        assert_eq!(
            kind_of("T | where a !contains_cs 'x'", "!contains_cs"),
            Some(KqlTokenKind::Keyword)
        );
        assert_eq!(
            kind_of(r#"T | where p == @"C:\dir\" | take 1"#, r#"@"C:\dir\""#),
            Some(KqlTokenKind::String)
        );
        assert_eq!(
            kind_of(r#"T | where s == h"secret""#, r#"h"secret""#),
            Some(KqlTokenKind::String)
        );
        assert_eq!(
            kind_of("T | project ['a|b'] ", "'a|b'"),
            Some(KqlTokenKind::String)
        );
        assert_eq!(
            kind_of("T | mv-expand x to typeof(long)", "mv-expand"),
            Some(KqlTokenKind::Operator)
        );
        assert_eq!(
            kind_of("T | mv-expand x to typeof(long)", "long"),
            Some(KqlTokenKind::Type)
        );
        assert_eq!(
            kind_of("T | extend d = datetime(2024-01-01)", "datetime"),
            Some(KqlTokenKind::Type)
        );
        assert_eq!(
            kind_of("T | render timechart", "timechart"),
            Some(KqlTokenKind::Keyword)
        );
        assert_eq!(
            kind_of(".show tables", ".show"),
            Some(KqlTokenKind::Command)
        );
        assert_eq!(
            kind_of(".create-or-alter function F() { T }", ".create-or-alter"),
            Some(KqlTokenKind::Command)
        );
        assert_eq!(kind_of("let x = 1;", "let"), Some(KqlTokenKind::Operator));
        assert_eq!(
            kind_of("T | where ok == true", "true"),
            Some(KqlTokenKind::Constant)
        );
        // `where` as a column name after a non-pipe is plain.
        assert_eq!(kind_of("T | project where", "where"), None);
        // An unterminated string paints to the end of the line.
        assert_eq!(
            kind_of("T | where a == \"open", "\"open"),
            Some(KqlTokenKind::String)
        );
    }

    #[test]
    fn a_multi_line_string_may_have_a_prefix() {
        for open in ["```", "h```", "@~~~"] {
            let states = line_states(&format!("print {open}a\nb"));
            assert!(states[1].fence.is_some(), "{open}");
        }
    }

    #[test]
    fn multi_line_strings_carry_across_lines() {
        let text = "let s = ```first\nsecond | where\nthird``` | take 1;\nT | take 2";
        let states = line_states(text);
        assert_eq!(states.len(), 4);
        assert_eq!(states[0].fence, None);
        assert_eq!(states[1].fence, Some(b'`'));
        assert_eq!(states[2].fence, Some(b'`'));
        assert_eq!(states[3].fence, None);
        let lines: Vec<&str> = text.split('\n').collect();
        let (t1, s1) = classify_line(lines[1], states[1]);
        assert_eq!(
            t1,
            vec![KqlToken {
                start: 0,
                end: lines[1].len(),
                kind: KqlTokenKind::String
            }]
        );
        assert_eq!(s1, states[2]);
        let (t2, s2) = classify_line(lines[2], states[2]);
        assert_eq!(
            t2[0],
            KqlToken {
                start: 0,
                end: 8,
                kind: KqlTokenKind::String
            }
        );
        assert!(
            t2.iter()
                .any(|t| t.kind == KqlTokenKind::Operator && &lines[2][t.start..t.end] == "take")
        );
        assert_eq!(s2.fence, None);
        let (_, s0) = classify_line(lines[0], states[0]);
        assert_eq!(s0, states[1]);
        // Tilde fences too.
        assert_eq!(line_states("print ~~~a\nb~~~\nT")[1].fence, Some(b'~'));
    }

    #[test]
    fn tokens_are_in_bounds_and_ordered() {
        for line in [
            "",
            "   ",
            "T | where x == 'unterminated",
            "é | project ü = 'ä' // ö",
            "```",
            "x~~~y",
        ] {
            for entry in [KqlLineState::default(), KqlLineState { fence: Some(b'`') }] {
                let (tokens, _) = classify_line(line, entry);
                let mut last = 0;
                for t in tokens {
                    assert!(t.start >= last && t.start < t.end && t.end <= line.len());
                    assert!(line.is_char_boundary(t.start) && line.is_char_boundary(t.end));
                    last = t.end;
                }
            }
        }
    }
}
