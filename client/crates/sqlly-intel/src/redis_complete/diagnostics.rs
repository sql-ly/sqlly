//! Live checks for a Redis script: the lines the editor underlines while you
//! type. Everything here is pure and allocation-light, so the editor can run
//! it on a background thread after each keystroke.

use std::sync::Arc;

use super::AclRules;
use crate::query::safety::redis::{
    ON_NODE_COMMAND, RedisCommand, RedisParseError, multi_key_arguments, tokenize_line_spans,
};
use crate::redis_complete::spec::CommandSpec;
use crate::redis_complete::vocabulary::{CommandVocabulary, VocabularySource};

/// How strongly a finding is marked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedisDiagnosticSeverity {
    /// The server would refuse or misread the line.
    Error,
    /// Valid, but worth a second look.
    Warning,
}

/// One underlined span of the script.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedisDiagnostic {
    /// 1-based line, as the editor shows it.
    pub line: usize,
    /// Byte offsets into the whole script.
    pub start: usize,
    pub end: usize,
    pub severity: RedisDiagnosticSeverity,
    pub message: String,
    /// The longer text shown under the message.
    pub explainer: Option<String>,
}

/// What a check needs to know about the connection.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticsOptions {
    /// The ACL rules of the connected user; a command they refuse gets a
    /// warning, since the server would answer `NOPERM`.
    pub acl: Option<Arc<AclRules>>,
    /// The connection is pinned to Redis Cluster, so the checks flag what a
    /// cluster refuses.
    pub cluster: bool,
    /// The 1-based line the caret is on; it is left alone so a command still
    /// being typed never lights up.
    pub caret_line: Option<usize>,
}

/// Check every command line of `text`.
pub fn diagnostics(
    text: &str,
    vocabulary: &CommandVocabulary,
    options: DiagnosticsOptions,
) -> Vec<RedisDiagnostic> {
    let mut found = Vec::new();
    let server_sourced = matches!(vocabulary.source, VocabularySource::Server { .. });
    let mut offset = 0usize;
    for (index, raw) in text.split('\n').enumerate() {
        let line = index + 1;
        let trimmed = raw.trim_end_matches('\r');
        let start = offset + trimmed.len() - trimmed.trim_start().len();
        let body = trimmed.trim();
        offset += raw.len() + 1;
        if body.is_empty()
            || body.starts_with('#')
            || body.starts_with("--")
            || body.starts_with('[')
            || body.starts_with('{')
            || options.caret_line == Some(line)
        {
            continue;
        }
        let (mut args, mut spans) = match tokenize_line_spans(body, line) {
            Ok(parsed) => parsed,
            Err(error) => {
                found.push(RedisDiagnostic {
                    line,
                    start,
                    end: start + body.len(),
                    severity: RedisDiagnosticSeverity::Error,
                    message: parse_error_message(&error),
                    explainer: None,
                });
                continue;
            }
        };
        let Some(first) = args.first() else {
            continue;
        };
        let mut name = String::from_utf8_lossy(first).to_ascii_uppercase();
        // `SQLLY.ON <target> <command …>` runs the wrapped command on the
        // named nodes: check that command, with spans on its own words. It
        // never goes through slot routing, so the cluster rules stay out.
        let wrapped = name == ON_NODE_COMMAND && args.len() >= 3;
        if wrapped {
            args.drain(..2);
            spans.drain(..2);
            name = String::from_utf8_lossy(&args[0]).to_ascii_uppercase();
        }
        // SQLly's other virtual commands are checked when the vocabulary
        // describes them, and never called unknown.
        if name.starts_with("SQLLY.") && vocabulary.get(&name).is_none() {
            continue;
        }
        let span = |index: usize| {
            spans
                .get(index)
                .map(|(a, b)| (start + a, start + b))
                .unwrap_or((start, start + body.len()))
        };
        let Some(spec) = vocabulary.get(&name) else {
            found.push(RedisDiagnostic {
                line,
                start: span(0).0,
                end: span(0).1,
                severity: if server_sourced {
                    RedisDiagnosticSeverity::Error
                } else {
                    RedisDiagnosticSeverity::Warning
                },
                message: format!("Unknown command {name}"),
                explainer: (!server_sourced).then(|| {
                    "The server did not report its command list, so this is checked against the bundled Redis command set; a newer or module command may still be valid.".to_string()
                }),
            });
            continue;
        };
        let words = if spec.is_container() && args.len() > 1 {
            let sub = String::from_utf8_lossy(&args[1]).to_ascii_uppercase();
            if !spec.subcommands.contains_key(&sub) && spec.arguments.is_empty() {
                found.push(RedisDiagnostic {
                    line,
                    start: span(1).0,
                    end: span(1).1,
                    severity: RedisDiagnosticSeverity::Error,
                    message: format!("Unknown {name} subcommand {}", sub.to_ascii_lowercase()),
                    explainer: None,
                });
                continue;
            }
            2
        } else {
            1
        };
        let resolved = vocabulary
            .resolve(
                &args
                    .iter()
                    .map(|a| String::from_utf8_lossy(a).to_string())
                    .collect::<Vec<_>>(),
            )
            .map(|(spec, _)| spec)
            .unwrap_or(spec);
        if resolved.deprecated_since.is_some() {
            let replacement = resolved
                .replaced_by
                .as_deref()
                .map(|r| format!(" Use {r} instead."))
                .unwrap_or_default();
            let since = resolved
                .deprecated_since
                .as_deref()
                .filter(|s| *s != "deprecated")
                .map(|s| format!("Deprecated since Redis {s}."));
            found.push(RedisDiagnostic {
                line,
                start: span(0).0,
                end: span(words - 1).1,
                severity: RedisDiagnosticSeverity::Warning,
                message: format!("{} is deprecated.{}", resolved.name, replacement),
                explainer: since,
            });
        }
        if options
            .acl
            .as_deref()
            .is_some_and(|rules| !rules.allows(resolved))
        {
            found.push(RedisDiagnostic {
                line,
                start: span(0).0,
                end: span(0).1,
                severity: RedisDiagnosticSeverity::Warning,
                message: format!(
                    "The ACL user of this connection may not run {}",
                    resolved.name
                ),
                explainer: None,
            });
        }
        if let Some(found_numkeys) =
            super::scripting::check_numkeys(&name, &args, &spans, start, line)
        {
            found.push(found_numkeys);
        }
        let arity = resolved.info.arity;
        if arity > 0 {
            let given = args.len().saturating_sub(words);
            if args.len() != arity as usize {
                found.push(RedisDiagnostic {
                    line,
                    start: span(0).0,
                    end: span(args.len().saturating_sub(1)).1,
                    severity: RedisDiagnosticSeverity::Error,
                    message: format!(
                        "{} takes exactly {} argument{}, but this line has {}",
                        resolved.name,
                        arity as usize - words,
                        if arity as usize - words == 1 { "" } else { "s" },
                        given
                    ),
                    explainer: None,
                });
            }
        } else if arity < -1 {
            let minimum = (-arity) as usize - words;
            let given = args.len().saturating_sub(words);
            if given < minimum {
                found.push(RedisDiagnostic {
                    line,
                    start: span(0).0,
                    end: span(args.len().saturating_sub(1)).1,
                    severity: RedisDiagnosticSeverity::Error,
                    message: format!(
                        "{} needs at least {} argument{}, but this line has {}",
                        resolved.name,
                        minimum,
                        if minimum == 1 { "" } else { "s" },
                        given
                    ),
                    explainer: None,
                });
            }
        }
        if options.cluster && !wrapped {
            check_cluster_line(&name, resolved, &args, line, start, body, &mut found);
        }
    }
    found
}

/// The hash slots of the key names a line passes, for the cross-slot
/// check: keys from the command's key specs when the vocabulary has them
/// (EVAL/FCALL's numkeys, GEORADIUS … STORE, ZUNIONSTORE's destination),
/// else from the engine's own table of multi-key commands.
fn key_slots(name: &str, spec: &CommandSpec, args: &[Vec<u8>]) -> Option<Vec<u16>> {
    use crate::query::safety::redis::key_slot;
    let Some(mut keys) = spec.info.keys_in(args) else {
        let command = RedisCommand {
            line: 0,
            args: args.to_vec(),
        };
        return multi_key_arguments(&command).map(|keys| keys.into_iter().map(key_slot).collect());
    };
    // SORT's STORE destination has an "unknown" spec (the keyword may sit
    // anywhere); the server finds it by scanning, and so does this.
    if matches!(name, "SORT" | "SORT_RO")
        && let Some(at) = args
            .iter()
            .skip(2)
            .rposition(|a| a.eq_ignore_ascii_case(b"STORE"))
        && let Some(dest) = args.get(at + 3)
    {
        keys.push(dest.as_slice());
    }
    Some(keys.into_iter().map(key_slot).collect())
}

fn parse_error_message(error: &RedisParseError) -> String {
    match error {
        RedisParseError::UnterminatedQuote { .. } => "Unclosed quote".to_string(),
        RedisParseError::TextAfterQuote { .. } => "Text after a closing quote".to_string(),
        RedisParseError::InvalidEscape { .. } => "Invalid \\x escape".to_string(),
        RedisParseError::InvalidJson { .. } => "Not a command or JSON argument list".to_string(),
        RedisParseError::Empty => "No command on this line".to_string(),
    }
}

/// Lines a Redis Cluster refuses at run time (the same rules the engine
/// applies), flagged before the run.
fn check_cluster_line(
    name: &str,
    spec: &CommandSpec,
    args: &[Vec<u8>],
    line: usize,
    start: usize,
    body: &str,
    found: &mut Vec<RedisDiagnostic>,
) {
    let text =
        |index: usize| String::from_utf8_lossy(args.get(index).unwrap_or(&Vec::new())).to_string();
    let whole = (start, start + body.len());
    let message = match name {
        "KEYS" => Some("KEYS walks the whole keyspace and is refused on a cluster; use SCAN or the Key Browser".to_string()),
        "SCAN" => Some("A SCAN cursor belongs to one node, so SCAN is refused on a cluster; use SQLLY.KEYS <pattern> instead".to_string()),
        "MOVE" => Some("MOVE is refused on a cluster: there is only database 0".to_string()),
        "MULTI" | "EXEC" | "DISCARD" => Some(format!("{name} is not available on a cluster connection")),
        "SELECT" => (text(1).trim() != "0").then(|| format!("SELECT {} is refused on a cluster: there is only database 0", text(1).trim())),
        "COPY" => args
            .iter()
            .position(|a| a.eq_ignore_ascii_case(b"DB"))
            .filter(|at| args.get(at + 1).is_some_and(|db| String::from_utf8_lossy(db).trim() != "0"))
            .map(|_| "COPY … DB is refused on a cluster: there is only database 0".to_string()),
        _ => None,
    };
    if let Some(message) = message {
        found.push(RedisDiagnostic {
            line,
            start: whole.0,
            end: whole.1,
            severity: RedisDiagnosticSeverity::Warning,
            message,
            explainer: None,
        });
        return;
    }
    let Some(mut slots) = key_slots(name, spec, args) else {
        return;
    };
    slots.sort_unstable();
    slots.dedup();
    if slots.len() > 1 {
        found.push(RedisDiagnostic {
            line,
            start: whole.0,
            end: whole.1,
            severity: RedisDiagnosticSeverity::Error,
            message: format!(
                "{name} names keys in {} different hash slots; a cluster runs it only when every key maps to one slot",
                slots.len()
            ),
            explainer: Some("Give the keys a common {hash tag}, such as user:{42}:a and user:{42}:b.".to_string()),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_the_acl_user_lacks_is_warned_not_errored() {
        let rules = AclRules::new(vec!["+@read".into(), "-@dangerous".into()]);
        let found = diagnostics(
            "GET k\nSET k v\nSQLLY.KEYS *",
            crate::redis_complete::vocabulary::bundled(),
            DiagnosticsOptions {
                acl: Some(Arc::new(rules)),
                caret_line: None,
                cluster: false,
            },
        );
        let messages: Vec<&str> = found.iter().map(|d| d.message.as_str()).collect();
        assert_eq!(
            messages,
            ["The ACL user of this connection may not run SET"]
        );
        assert_eq!(found[0].severity, RedisDiagnosticSeverity::Warning);
    }

    fn check(text: &str, cluster: bool) -> Vec<String> {
        diagnostics(
            text,
            crate::redis_complete::vocabulary::bundled(),
            DiagnosticsOptions {
                cluster,
                caret_line: None,
                acl: None,
            },
        )
        .into_iter()
        .map(|d| format!("{}:{:?}:{}", d.line, d.severity, d.message))
        .collect()
    }

    #[test]
    fn a_correct_script_is_clean() {
        assert!(check("SET k v\nGET k\nCONFIG GET maxmemory\nHSET h f 1", false).is_empty());
    }

    #[test]
    fn unknown_command_and_subcommand_are_flagged() {
        assert_eq!(
            check("GETT k\nCONFIG GT maxmemory", false),
            vec![
                "1:Warning:Unknown command GETT".to_string(),
                "2:Error:Unknown CONFIG subcommand gt".to_string(),
            ]
        );
    }

    #[test]
    fn wrong_argument_count_is_flagged_with_the_count() {
        assert_eq!(
            check("SET k\nGET a b\nCONFIG GET", false),
            vec![
                "1:Error:SET needs at least 2 arguments, but this line has 1".to_string(),
                "2:Error:GET takes exactly 1 argument, but this line has 2".to_string(),
                "3:Error:CONFIG GET needs at least 1 argument, but this line has 0".to_string(),
            ]
        );
    }

    /// Module commands register with arity -1, so the bundle carries the
    /// arity their documented arguments imply (scripts/import-redis-module-
    /// commands.py): too few arguments are caught, correct lines are clean.
    #[test]
    fn module_commands_check_their_documented_argument_count() {
        assert!(
            check(
                "JSON.GET doc\nJSON.GET doc $.a $.b\nJSON.SET doc $ 1 NX\nTS.ADD temp * 21.5\nTS.ADD temp * 21.5 RETENTION 60000 LABELS room a\nBF.ADD seen alice\nCF.ADD seen bob\nTS.CREATE temp\nJSON.MGET a b $\nFT.SEARCH idx \"*\"",
                false
            )
            .is_empty()
        );
        assert_eq!(
            check(
                "JSON.GET\nTS.ADD temp 1\nBF.ADD seen\nBF.ADD seen a b",
                false
            ),
            vec![
                "1:Error:JSON.GET needs at least 1 argument, but this line has 0".to_string(),
                "2:Error:TS.ADD needs at least 3 arguments, but this line has 2".to_string(),
                "3:Error:BF.ADD takes exactly 2 arguments, but this line has 1".to_string(),
                "4:Error:BF.ADD takes exactly 2 arguments, but this line has 3".to_string(),
            ]
        );
    }

    #[test]
    fn a_minimum_is_respected() {
        assert!(check("MSET a 1 b 2", false).is_empty());
        assert_eq!(
            check("MSET a", false),
            vec!["1:Error:MSET needs at least 2 arguments, but this line has 1".to_string()]
        );
    }

    #[test]
    fn deprecated_commands_name_their_replacement() {
        let found = diagnostics(
            "BRPOPLPUSH a b 0",
            crate::redis_complete::vocabulary::bundled(),
            DiagnosticsOptions::default(),
        );
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].severity, RedisDiagnosticSeverity::Warning);
        assert_eq!(
            found[0].message,
            "BRPOPLPUSH is deprecated. Use BLMOVE with the RIGHT and LEFT arguments instead."
        );
    }

    #[test]
    fn the_caret_line_and_skipped_lines_are_left_alone() {
        let found = diagnostics(
            "# comment\nGETT k\nSQLLY.KEYS user:* 10\n[\"GETT\", \"k\"]",
            crate::redis_complete::vocabulary::bundled(),
            DiagnosticsOptions {
                cluster: false,
                caret_line: Some(2),
                acl: None,
            },
        );
        assert!(found.is_empty());
    }

    #[test]
    fn an_unclosed_quote_is_marked_on_its_line() {
        assert_eq!(
            check("SET k \"value", false),
            vec!["1:Error:Unclosed quote".to_string()]
        );
    }

    #[test]
    fn a_cluster_refusal_and_a_cross_slot_line_are_flagged_only_for_clusters() {
        assert!(check("KEYS *\nMGET a b", false).is_empty());
        assert_eq!(
            check("KEYS *\nMGET a b\nSELECT 0\nMGET {u}:a {u}:b", true),
            vec![
                "1:Warning:KEYS walks the whole keyspace and is refused on a cluster; use SCAN or the Key Browser".to_string(),
                "2:Error:MGET names keys in 2 different hash slots; a cluster runs it only when every key maps to one slot".to_string(),
            ]
        );
    }

    #[test]
    fn the_command_under_sqlly_on_is_checked_on_its_own_words() {
        // (FLUSHDB's optional argument is not checked word by word, so a
        // count error stands in for "the wrapped command is checked".)
        let text = "SQLLY.ON masters GET a b";
        let found = diagnostics(
            text,
            crate::redis_complete::vocabulary::bundled(),
            DiagnosticsOptions::default(),
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0].message,
            "GET takes exactly 1 argument, but this line has 2"
        );
        assert_eq!(&text[found[0].start..found[0].end], "GET a b");
        assert_eq!(
            check("SQLLY.ON replicas GETT k", false),
            vec!["1:Warning:Unknown command GETT".to_string()]
        );
        // Wrapped commands skip slot routing, so cluster rules stay out.
        assert!(check("SQLLY.ON masters KEYS *\nSQLLY.ON all MGET a b", true).is_empty());
        // The ACL user still needs the wrapped command.
        let found = diagnostics(
            "SQLLY.ON masters SET k v",
            crate::redis_complete::vocabulary::bundled(),
            DiagnosticsOptions {
                acl: Some(Arc::new(AclRules::new(vec!["+@read".into()]))),
                ..Default::default()
            },
        );
        assert_eq!(found.len(), 1);
        assert!(found[0].message.ends_with("may not run SET"));
        // SQLLY.ON with no command is checked as itself.
        assert_eq!(
            check("SQLLY.ON masters", false),
            vec!["1:Error:SQLLY.ON needs at least 2 arguments, but this line has 1".to_string()]
        );
        // Other virtual commands: checked when known, never called unknown.
        assert!(check("SQLLY.KEYS user:* 10\nSQLLY.XGROUPS events", false).is_empty());
        assert_eq!(
            check("SQLLY.SERVERINFO extra", false),
            vec![
                "1:Error:SQLLY.SERVERINFO takes exactly 0 arguments, but this line has 1"
                    .to_string()
            ]
        );
    }

    #[test]
    fn cross_slot_checks_find_keys_from_the_key_specs() {
        let cross = |text: &str| {
            check(text, true)
                .iter()
                .any(|m| m.contains("different hash slots"))
        };
        assert!(cross("EVAL \"return 1\" 2 a b"));
        assert!(!cross("EVAL \"return 1\" 2 {u}:a {u}:b"));
        assert!(
            !cross("EVAL \"return 1\" 1 a b"),
            "b is an argument, not a key"
        );
        assert!(cross("FCALL f 2 a b"));
        assert!(cross("ZUNIONSTORE a 1 b"));
        assert!(!cross("ZUNIONSTORE {z}:a 2 {z}:b {z}:c WEIGHTS 1 2"));
        assert!(cross("GEORADIUS a 0 0 10 km STORE b"));
        assert!(!cross("GEORADIUS {g}:a 0 0 10 km STOREDIST {g}:b"));
        assert!(cross("SORT a BY nosort STORE b"));
        assert!(!cross("SORT {s}:a LIMIT 0 10 STORE {s}:b"));
        assert!(cross("XREAD COUNT 1 STREAMS a b 0 0"));
        assert!(!cross("XREAD STREAMS a 0"));
        assert!(cross("MSET a 1 b 2"));
        assert!(!cross("GET a"));
        assert!(!cross("OBJECT ENCODING a"));
    }

    #[test]
    fn spans_point_at_the_command_word() {
        let found = diagnostics(
            "  GETT k",
            crate::redis_complete::vocabulary::bundled(),
            DiagnosticsOptions::default(),
        );
        assert_eq!(found[0].start, 2);
        assert_eq!(found[0].end, 6);
    }
}
