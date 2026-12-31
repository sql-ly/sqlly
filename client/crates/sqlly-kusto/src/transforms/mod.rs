//! Shaping data inside the cluster: update policies, materialized views,
//! external tables, continuous export, deduplication, and the resource
//! templates that connect a stream to a database.
//!
//! Each builder yields a script to review and a list of what is wrong with
//! it. Rules come from the documentation; the cluster has the last word, and
//! the test queries here ask it.

pub mod connection;
pub mod dedup;
pub mod export;
pub mod external_table;
pub mod materialized_view;
pub mod update_policy;

use sqlly_lang::kql::lexer::{Token, TokenKind, lex};

/// A query's tokens without blanks and comments.
fn code(query: &str) -> Vec<(Token, &str)> {
    lex(query)
        .into_iter()
        .filter(|token| !token.kind.is_trivia())
        .map(|token| {
            let text = token.text(query);
            (token, text)
        })
        .collect()
}

/// Whether the query calls any of `functions`, and which one first.
fn calls<'a>(query: &str, functions: &[&'a str]) -> Option<&'a str> {
    let tokens = code(query);
    tokens.windows(2).find_map(|pair| {
        (pair[0].0.kind == TokenKind::Ident && pair[1].0.kind == TokenKind::LParen)
            .then(|| functions.iter().find(|f| **f == pair[0].1).copied())
            .flatten()
    })
}

/// The operators after each `|` outside brackets, in order.
fn operators(query: &str) -> Vec<String> {
    let mut depth = 0usize;
    let mut out = Vec::new();
    let tokens = code(query);
    for (at, (token, _)) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth = depth.saturating_sub(1);
            }
            TokenKind::Pipe if depth == 0 => {
                if let Some((_, text)) = tokens.get(at + 1) {
                    out.push(text.to_ascii_lowercase());
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether the query is blank, or ends inside a string.
fn incomplete(query: &str) -> bool {
    let tokens = code(query);
    tokens.is_empty()
        || tokens
            .iter()
            .any(|(token, _)| token.kind == TokenKind::Unknown)
}

/// The query without a closing `;`.
fn body(query: &str) -> &str {
    query.trim().trim_end_matches([';', ' ', '\t', '\r', '\n'])
}

/// ` with (a=b, …)`, or nothing.
fn with(properties: &[String]) -> String {
    if properties.is_empty() {
        String::new()
    } else {
        format!(" with ({})", properties.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_strings_and_subqueries_do_not_count() {
        let query = "T // | sort by a\n| where x == '| take 1' and y in ((S | take 5))\n| summarize count() by z";
        assert_eq!(operators(query), ["where", "summarize"]);
        assert_eq!(calls(query, &["count"]), Some("count"));
        assert_eq!(calls("T | where now == 1 // now()", &["now"]), None);
        assert!(incomplete(" // nothing"));
        assert!(incomplete("T | where a == 'x"));
        assert!(!incomplete("T"));
    }
}
