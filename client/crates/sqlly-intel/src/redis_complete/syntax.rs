//! Syntax highlighting for Redis command lines: which words are the
//! command, which are option keywords, which are key names, and which are
//! literals. The command's own documentation decides — the same argument
//! walk completion uses — so `ZRANGE k 0 -1 WITHSCORES` paints `k` as a key
//! and `WITHSCORES` as an option without a hand-kept list.

use super::context::{Word, expectation, on_node_prefix_len, split_words};
use super::spec::ArgType;
use super::vocabulary::CommandVocabulary;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisTokenKind {
    /// The command name, a subcommand, or an `SQLLY.` tool.
    Command,
    /// A fixed keyword in the command's syntax (`WITHSCORES`, `LIMIT`, `EX`).
    Option,
    /// An argument documented as a key or a key pattern.
    Key,
    /// A quoted word.
    String,
    /// An integer, a float, or a timestamp argument.
    Number,
    /// A `#` or `--` comment through the end of the line.
    Comment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RedisToken {
    /// Byte offset in the line, inclusive.
    pub start: usize,
    /// Byte offset in the line, exclusive.
    pub end: usize,
    pub kind: RedisTokenKind,
}

/// The styled words of one command line. Words left out draw in the plain
/// text color. Never panics on odd input: an unparseable line yields what
/// can be told at a glance (quotes, numbers).
pub fn classify_line(line: &str, vocabulary: &CommandVocabulary) -> Vec<RedisToken> {
    let words = split_words(line, 0);
    let mut tokens = Vec::new();
    if words.is_empty() {
        return tokens;
    }
    if is_comment(&words[0]) {
        return vec![RedisToken {
            start: words[0].start,
            end: line.len(),
            kind: RedisTokenKind::Comment,
        }];
    }

    let skip = on_node_prefix_len(&words);
    // Each `SQLLY.ON` is a command word; the node target after it is not.
    for word in words[..skip].iter().step_by(2) {
        tokens.push(RedisToken {
            start: word.start,
            end: word.end,
            kind: RedisTokenKind::Command,
        });
    }
    let names: Vec<String> = words.iter().map(|w| w.text.to_ascii_uppercase()).collect();
    let resolved = if names.len() > skip {
        vocabulary.resolve(&names[skip..])
    } else {
        None
    };

    let (command_words, rest_from) = match resolved {
        Some((spec, consumed)) => {
            let end = (skip + consumed).min(words.len());
            for word in &words[skip..end] {
                tokens.push(RedisToken {
                    start: word.start,
                    end: word.end,
                    kind: RedisTokenKind::Command,
                });
            }
            (Some(spec), end)
        }
        None => {
            // An `SQLLY.` tool the vocabulary does not describe still has a
            // command name as its first word.
            if names[skip].starts_with("SQLLY.") {
                tokens.push(RedisToken {
                    start: words[skip].start,
                    end: words[skip].end,
                    kind: RedisTokenKind::Command,
                });
            }
            (None, skip + 1)
        }
    };

    for index in rest_from..words.len() {
        let word = &words[index];
        let kind = if word.quoted {
            Some(RedisTokenKind::String)
        } else if let Some(spec) = command_words {
            classify_argument(spec, &words[rest_from..index], word).or_else(|| numeric(word))
        } else {
            numeric(word)
        };
        if let Some(kind) = kind {
            tokens.push(RedisToken {
                start: word.start,
                end: word.end,
                kind,
            });
        }
    }
    tokens
}

fn is_comment(word: &Word) -> bool {
    word.text.starts_with('#') || word.text.starts_with("--")
}

/// What the documented syntax says about the word after `typed` arguments.
fn classify_argument(
    spec: &super::spec::CommandSpec,
    typed: &[Word],
    word: &Word,
) -> Option<RedisTokenKind> {
    let typed: Vec<String> = typed.iter().map(|w| w.text.clone()).collect();
    let slot = expectation(spec, &typed);
    let upper = word.text.to_ascii_uppercase();
    if slot.tokens.iter().any(|(token, _)| *token == upper) {
        return Some(RedisTokenKind::Option);
    }
    match slot.positional.map(|arg| arg.arg_type) {
        Some(ArgType::Key) | Some(ArgType::Pattern) => Some(RedisTokenKind::Key),
        Some(ArgType::Integer) | Some(ArgType::Double) | Some(ArgType::UnixTime) => {
            Some(RedisTokenKind::Number)
        }
        _ => None,
    }
}

/// A bare integer or decimal. Scientific notation and `inf`/`nan` are
/// left plain: a key may be named `e5` or `nan` and only the command's
/// documentation can tell.
fn numeric(word: &Word) -> Option<RedisTokenKind> {
    let text = word.text.as_str();
    let body = text.strip_prefix('-').unwrap_or(text);
    let numeric = !body.is_empty()
        && body.chars().all(|c| c.is_ascii_digit() || c == '.')
        && body.bytes().any(|b| b.is_ascii_digit());
    numeric.then_some(RedisTokenKind::Number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis_complete::bundled;

    fn kinds(line: &str) -> Vec<(String, RedisTokenKind)> {
        classify_line(line, bundled())
            .into_iter()
            .map(|token| (line[token.start..token.end].to_string(), token.kind))
            .collect()
    }

    #[test]
    fn a_command_line_is_colored_by_the_documented_argument_roles() {
        assert_eq!(
            kinds("GET my:key"),
            vec![
                ("GET".into(), RedisTokenKind::Command),
                ("my:key".into(), RedisTokenKind::Key),
            ]
        );
        assert_eq!(
            kinds("ZRANGE k 0 -1 WITHSCORES LIMIT 0 5"),
            vec![
                ("ZRANGE".into(), RedisTokenKind::Command),
                ("k".into(), RedisTokenKind::Key),
                ("0".into(), RedisTokenKind::Number),
                ("-1".into(), RedisTokenKind::Number),
                ("WITHSCORES".into(), RedisTokenKind::Option),
                ("LIMIT".into(), RedisTokenKind::Option),
                ("0".into(), RedisTokenKind::Number),
                ("5".into(), RedisTokenKind::Number),
            ]
        );
    }

    #[test]
    fn subcommands_and_their_options_are_told_apart() {
        assert_eq!(
            kinds("CONFIG GET maxmemory"),
            vec![
                ("CONFIG".into(), RedisTokenKind::Command),
                ("GET".into(), RedisTokenKind::Command),
            ]
        );
        assert_eq!(
            kinds("SET k \"a b\" 10 EX 20"),
            vec![
                ("SET".into(), RedisTokenKind::Command),
                ("k".into(), RedisTokenKind::Key),
                ("\"a b\"".into(), RedisTokenKind::String),
                ("10".into(), RedisTokenKind::Number),
                ("EX".into(), RedisTokenKind::Option),
                ("20".into(), RedisTokenKind::Number),
            ]
        );
    }

    #[test]
    fn comments_run_to_the_end_of_the_line() {
        assert_eq!(
            kinds("# flush the cache: DEL cache:* 5"),
            vec![(
                "# flush the cache: DEL cache:* 5".into(),
                RedisTokenKind::Comment,
            )]
        );
        assert_eq!(
            kinds("-- a note"),
            vec![("-- a note".into(), RedisTokenKind::Comment)]
        );
        assert!(kinds("").is_empty());
        assert!(kinds("   ").is_empty());
    }

    #[test]
    fn a_command_sent_to_one_cluster_node_keeps_its_target_plain() {
        assert_eq!(
            kinds("SQLLY.ON 127.0.0.1:6379 GET a"),
            vec![
                ("SQLLY.ON".into(), RedisTokenKind::Command),
                ("GET".into(), RedisTokenKind::Command),
                ("a".into(), RedisTokenKind::Key),
            ]
        );
    }

    #[test]
    fn lines_the_vocabulary_does_not_know_still_color_quotes_and_numbers() {
        assert_eq!(
            kinds("NOFUNC k \"v\" 1 nan e5"),
            vec![
                ("\"v\"".into(), RedisTokenKind::String),
                ("1".into(), RedisTokenKind::Number),
            ]
        );
        assert_eq!(
            kinds("SQLLY.KEYS user:* 100"),
            vec![
                ("SQLLY.KEYS".into(), RedisTokenKind::Command),
                ("user:*".into(), RedisTokenKind::Key),
                ("100".into(), RedisTokenKind::Number),
            ]
        );
        // A JSON document pasted on its own line is not a command.
        assert_eq!(
            kinds("{ \"n\": 4 }"),
            vec![
                ("\"n\"".into(), RedisTokenKind::String),
                ("4".into(), RedisTokenKind::Number),
            ]
        );
    }

    #[test]
    fn every_token_is_a_whole_word_inside_the_line() {
        let vocabulary = bundled();
        for line in [
            "SET k v EX 10",
            "HGETALL h",
            "XADD s * f v",
            "FT.SEARCH idx \"@f:{x y}\" LIMIT 0 5",
            "DEL \"unterminated",
        ] {
            for token in classify_line(line, vocabulary) {
                assert!(token.start < token.end && token.end <= line.len());
                assert!(line.is_char_boundary(token.start) && line.is_char_boundary(token.end));
            }
        }
    }
}
