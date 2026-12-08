//! Authoring help for Lua scripts and Redis functions, kept lightweight:
//! no Lua parser, only the caret's line.
//!
//! - `EVAL` / `EVAL_RO` / `EVALSHA` / `FCALL` / `FCALL_RO`: the words after
//!   `numkeys` are labelled `KEYS[n]` or `ARGV[n]` in signature help, only
//!   the `KEYS` positions offer key names, and a `numkeys` that is not a
//!   number or names more keys than the line supplies is flagged.
//! - `FCALL` / `FCALL_RO` complete function names and `FUNCTION DELETE`
//!   library names from `FUNCTION LIST`, loaded the first time a slot needs
//!   them.
//! - Inside the quoted Lua body of `EVAL`, `SCRIPT LOAD` or
//!   `FUNCTION LOAD`: `redis.call(`, `redis.pcall(`, `KEYS[`, `ARGV[` and
//!   friends complete, and so do command names inside `redis.call('…')`.
//! - Templates for `EVAL`, a `FUNCTION LOAD` library and `FCALL`.

use super::complete::{RedisCompletion, starts_with_ci};
use super::context::{LineContext, SlotExpectation};
use super::diagnostics::{RedisDiagnostic, RedisDiagnosticSeverity};
use super::spec::CommandSpec;
use super::values::{ValueCatalog, insert_text};
use super::vocabulary::CommandVocabulary;
use crate::intellisense::{CompletionItem, CompletionKind, CompletionSource, SignatureHelp};

const LUA_SCORE: i32 = 95;
const NAME_SCORE: i32 = 89;

/// Label, what it writes, and the command with its placeholders (one line
/// each; `\n` inside the quoted library is the newline the server reads).
pub(super) const SCRIPT_TEMPLATES: &[(&str, &str, &str)] = &[
    (
        "eval-script",
        "EVAL a Lua script with one key and one argument",
        "EVAL \"${1:return redis.call('GET', KEYS[1])}\" ${2:1} ${3:key} ${4:arg}",
    ),
    (
        "function-load-library",
        "FUNCTION LOAD a Lua library that registers one function",
        "FUNCTION LOAD REPLACE \"#!lua name=${1:mylib}\\nredis.register_function('${2:myfunc}', function(keys, args) return ${3:redis.call('GET', keys[1])} end)\"",
    ),
    (
        "fcall-function",
        "FCALL a library function with one key and one argument",
        "FCALL ${1:myfunc} ${2:1} ${3:key} ${4:arg}",
    ),
];

/// The commands that take `script-or-function numkeys key… arg…`.
pub fn takes_numkeys(name: &str) -> bool {
    matches!(
        name,
        "EVAL" | "EVAL_RO" | "EVALSHA" | "EVALSHA_RO" | "FCALL" | "FCALL_RO"
    )
}

/// Where a word after `numkeys` lands in the script's view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptArgument {
    /// `KEYS[index]` of `count` keys (1-based).
    Key { index: usize, count: usize },
    /// `ARGV[index]` (1-based).
    Argv { index: usize },
}

/// What the word after `typed` is for the script, when `numkeys` is a
/// number and the caret is past it.
pub fn script_argument(spec: &CommandSpec, typed: &[String]) -> Option<ScriptArgument> {
    if !takes_numkeys(&spec.name) || typed.len() < 2 {
        return None;
    }
    let count = typed[1].trim().parse::<usize>().ok()?;
    let at = typed.len() - 2;
    Some(if at < count {
        ScriptArgument::Key {
            index: at + 1,
            count,
        }
    } else {
        ScriptArgument::Argv {
            index: at - count + 1,
        }
    })
}

/// True when the word after `typed` is a script argument rather than a key.
pub fn is_argv_slot(spec: &CommandSpec, typed: &[String]) -> bool {
    matches!(
        script_argument(spec, typed),
        Some(ScriptArgument::Argv { .. })
    )
}

/// Mark `KEYS[n]` / `ARGV[n]` on an `EVAL`-family card: the documented
/// `key` or `arg` argument is highlighted and explained as what the script
/// reads.
pub(super) fn annotate_signature(help: &mut SignatureHelp, spec: &CommandSpec, typed: &[String]) {
    let Some(position) = script_argument(spec, typed) else {
        return;
    };
    let reads_as = if spec.name.starts_with("FCALL") {
        ("keys", "args")
    } else {
        ("KEYS", "ARGV")
    };
    let (argument, label, doc) = match position {
        ScriptArgument::Key { index, count } => (
            "key",
            format!("{}[{index}]", reads_as.0),
            format!(
                "key {index} of {count}: the script reads it as {}[{index}]",
                reads_as.0
            ),
        ),
        ScriptArgument::Argv { index } => (
            "arg",
            format!("{}[{index}]", reads_as.1),
            format!(
                "argument {index}: the script reads it as {}[{index}]",
                reads_as.1
            ),
        ),
    };
    let Some(at) = spec.arguments.iter().position(|a| a.name == argument) else {
        return;
    };
    let Some(&range) = help.parameter_ranges.get(at) else {
        return;
    };
    help.parameters.push(label);
    help.parameter_ranges.push(range);
    help.parameter_docs.push(doc);
    help.active_parameter = Some(help.parameters.len() - 1);
}

/// The live check for an `EVAL`-family line: `numkeys` must be a whole
/// number no larger than the number of words after it.
pub(super) fn check_numkeys(
    name: &str,
    args: &[Vec<u8>],
    spans: &[(usize, usize)],
    start: usize,
    line: usize,
) -> Option<RedisDiagnostic> {
    if !takes_numkeys(name) || args.len() < 3 {
        return None;
    }
    let text = String::from_utf8_lossy(&args[2]).to_string();
    // A snippet placeholder (`${2:1}`) is filled in later.
    if text.contains("${") {
        return None;
    }
    let (a, b) = spans.get(2).copied()?;
    let message = match text.trim().parse::<i64>() {
        Err(_) => format!("numkeys must be a whole number, not {text}"),
        Ok(n) if n < 0 => "numkeys cannot be negative".to_string(),
        Ok(n) if n as usize > args.len() - 3 => {
            let given = args.len() - 3;
            format!(
                "numkeys is {n}, but only {given} argument{} follow{}",
                if given == 1 { "" } else { "s" },
                if given == 1 { "s" } else { "" }
            )
        }
        Ok(_) => return None,
    };
    Some(RedisDiagnostic {
        line,
        start: start + a,
        end: start + b,
        severity: RedisDiagnosticSeverity::Error,
        message,
        explainer: Some(
            "numkeys says how many of the following words are key names (KEYS); the rest are arguments (ARGV).".to_string(),
        ),
    })
}

/// Lua words offered inside a script body: `(label, detail)`.
const LUA_WORDS: &[(&str, &str)] = &[
    ("redis.call(", "run a command; an error stops the script"),
    (
        "redis.pcall(",
        "run a command; an error is returned as a value",
    ),
    ("redis.log(", "write to the server log"),
    ("redis.error_reply(", "return an error reply"),
    ("redis.status_reply(", "return a status reply"),
    ("redis.sha1hex(", "SHA1 of a string"),
    ("redis.setresp(", "choose the reply protocol for redis.call"),
    ("redis.set_repl(", "control script replication"),
    ("redis.LOG_DEBUG", "log level"),
    ("redis.LOG_VERBOSE", "log level"),
    ("redis.LOG_NOTICE", "log level"),
    ("redis.LOG_WARNING", "log level"),
    ("cjson.encode(", "Lua value to JSON"),
    ("cjson.decode(", "JSON to a Lua value"),
    ("tonumber(", "string to number"),
    ("tostring(", "value to string"),
    ("local", "Lua keyword"),
    ("return", "Lua keyword"),
    ("function", "Lua keyword"),
    ("then", "Lua keyword"),
    ("else", "Lua keyword"),
    ("elseif", "Lua keyword"),
    ("end", "Lua keyword"),
];
/// Only in `EVAL` scripts: the key and argument tables.
const EVAL_WORDS: &[(&str, &str)] = &[
    ("KEYS[", "the key names passed after numkeys"),
    ("ARGV[", "the arguments passed after the keys"),
];
/// Only in a `FUNCTION LOAD` library.
const LIBRARY_WORDS: &[(&str, &str)] = &[(
    "redis.register_function(",
    "register a function of this library",
)];

fn is_lua_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.'
}

/// True when `before` ends with `redis.call(` or `redis.pcall(` followed
/// by an opening Lua quote, so the caret is inside the command-name string.
fn opens_command_string(before: &str) -> bool {
    let rest = if let Some(rest) = before.strip_suffix("\\\"") {
        rest
    } else if let Some(rest) = before
        .strip_suffix('\'')
        .or_else(|| before.strip_suffix('"'))
    {
        rest
    } else {
        return false;
    };
    let Some(rest) = rest.trim_end().strip_suffix('(') else {
        return false;
    };
    let rest = rest.trim_end();
    rest.ends_with("redis.call") || rest.ends_with("redis.pcall")
}

/// Completion inside the quoted Lua body of `EVAL`, `EVAL_RO`,
/// `SCRIPT LOAD` or `FUNCTION LOAD`; `None` when the caret is not in one.
pub(super) fn complete_script_body(
    text: &str,
    ctx: &LineContext,
    spec: &CommandSpec,
    slot: &SlotExpectation<'_>,
    vocabulary: &CommandVocabulary,
) -> Option<RedisCompletion> {
    let is_eval = matches!(spec.name.as_str(), "EVAL" | "EVAL_RO");
    let is_library = spec.name == "FUNCTION LOAD";
    if !(is_eval || is_library || spec.name == "SCRIPT LOAD") || !ctx.current.quoted {
        return None;
    }
    let arg = slot.positional?;
    if !matches!(arg.name.as_str(), "script" | "function-code") {
        return None;
    }
    let cursor = ctx.current.end;
    let body_start = ctx.current.start + 1;
    let raw = text.get(body_start..cursor)?;
    let mut fragment_from = raw
        .bytes()
        .rposition(|b| !is_lua_word_byte(b))
        .map_or(0, |i| i + 1);
    // `\n`, `\t`, `\r` in the quoted body are escapes, not word letters.
    if fragment_from > 0
        && raw.as_bytes()[fragment_from - 1] == b'\\'
        && raw[fragment_from..].starts_with(['n', 't', 'r'])
    {
        fragment_from += 1;
    }
    let fragment = &raw[fragment_from..];
    let span = (body_start + fragment_from, cursor);
    let mut out = RedisCompletion {
        replace_start: span.0,
        reason: format!("Lua body of {}", spec.name),
        ..Default::default()
    };
    let push = |out: &mut RedisCompletion, label: &str, kind: CompletionKind, detail: &str| {
        out.items.push(CompletionItem {
            label: label.to_string(),
            insert_text: label.to_string(),
            kind,
            source: CompletionSource::Builtin,
            score: LUA_SCORE,
            detail: detail.to_string(),
            replace_span: Some(span),
        });
    };
    if opens_command_string(&raw[..fragment_from]) {
        out.reason = format!("command names inside redis.call in {}", spec.name);
        for (name, command) in &vocabulary.commands {
            if !name.starts_with("SQLLY.")
                && !command.is_internal()
                && starts_with_ci(name, fragment)
            {
                push(&mut out, name, CompletionKind::Function, &command.summary);
            }
        }
    } else if !fragment.is_empty() && !fragment.starts_with(|c: char| c.is_ascii_digit()) {
        let extra = if is_eval {
            EVAL_WORDS
        } else if is_library {
            LIBRARY_WORDS
        } else {
            &[]
        };
        for (word, detail) in LUA_WORDS.iter().chain(extra) {
            if starts_with_ci(word, fragment) && *word != fragment {
                let kind = if word.ends_with('(') {
                    CompletionKind::Function
                } else {
                    CompletionKind::Keyword
                };
                push(&mut out, word, kind, detail);
            }
        }
    }
    out.items.sort_by(|a, b| a.label.cmp(&b.label));
    Some(out)
}

/// Function and library names for `FCALL` / `FUNCTION DELETE`, and no key
/// names in the `ARGV` positions of an `EVAL`-family line.
pub(super) fn extend_completion(
    out: &mut RedisCompletion,
    spec: &CommandSpec,
    typed: &[String],
    slot: &SlotExpectation<'_>,
    prefix: &str,
    span: (usize, usize),
    values: &ValueCatalog,
) {
    if is_argv_slot(spec, typed) {
        out.items.retain(|item| item.kind != CompletionKind::Table);
    }
    let Some(arg) = slot.positional else {
        return;
    };
    let wants_function = spec.name.starts_with("FCALL") && arg.name == "function";
    let wants_library =
        spec.name == "FUNCTION DELETE" && matches!(arg.name.as_str(), "library-name" | "lib-name");
    if !(wants_function || wants_library) {
        return;
    }
    let Some(names) = values.functions() else {
        return;
    };
    let mut push = |label: &str, detail: String| {
        if starts_with_ci(label, prefix) && !out.items.iter().any(|i| i.label == label) {
            out.items.push(CompletionItem {
                label: label.to_string(),
                insert_text: insert_text(label),
                kind: CompletionKind::Function,
                source: CompletionSource::LiveMetadata,
                score: NAME_SCORE,
                detail,
                replace_span: Some(span),
            });
        }
    };
    if wants_function {
        for (function, library) in &names.functions {
            push(function, format!("function in library {library}"));
        }
    } else {
        for library in &names.libraries {
            push(library, "function library".to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::contents::{DetailRequest, FunctionNames};
    use super::super::values::ValueRequest;
    use super::*;
    use crate::redis_complete::{
        CompletionOptions, DiagnosticsOptions, KnownKey, RedisKeyIndex, RedisTokenKind, bundled,
        classify_line, complete, diagnostics, signature_help_at,
    };

    fn at(text: &str) -> (String, usize) {
        let cursor = text.find('|').expect("caret marker");
        (text.replacen('|', "", 1), cursor)
    }

    fn run(text: &str, values: &ValueCatalog, keys: &RedisKeyIndex) -> RedisCompletion {
        let (text, cursor) = at(text);
        complete(
            &text,
            cursor,
            bundled(),
            CompletionOptions {
                values,
                keys,
                ..CompletionOptions::default()
            },
        )
    }

    fn labels(out: &RedisCompletion) -> Vec<&str> {
        out.items.iter().map(|i| i.label.as_str()).collect()
    }

    fn keys() -> RedisKeyIndex {
        let mut keys = RedisKeyIndex::default();
        keys.replace(
            "0",
            [KnownKey {
                name: "user:1".into(),
                kind: "hash".into(),
            }],
        );
        keys
    }

    #[test]
    fn signature_help_labels_keys_and_arguments() {
        let active = |text: &str| {
            let (text, cursor) = at(text);
            let help = signature_help_at(&text, cursor, bundled()).expect("help");
            let i = help.active_parameter.unwrap();
            let (a, b) = help.parameter_ranges[i];
            (
                help.parameters[i].clone(),
                help.label[a..b].to_string(),
                help.parameter_docs[i].clone(),
            )
        };
        let (label, text, doc) = active("EVAL \"return 1\" 2 a |");
        assert_eq!(label, "KEYS[2]");
        assert!(text.contains("key"), "{text}");
        assert_eq!(doc, "key 2 of 2: the script reads it as KEYS[2]");
        let (label, text, _) = active("EVAL \"return 1\" 2 a b |");
        assert_eq!(label, "ARGV[1]");
        assert!(text.contains("arg"), "{text}");
        assert_eq!(active("FCALL f 0 |").0, "args[1]");
        assert_eq!(active("EVALSHA abc 1 |").0, "KEYS[1]");
        // Without a number the documented argument is marked as before.
        let (label, _, _) = active("EVAL \"return 1\" n |");
        assert!(label.contains("key"), "{label}");
    }

    #[test]
    fn only_the_keys_positions_offer_key_names() {
        let values = ValueCatalog::default();
        let keys = keys();
        assert_eq!(
            labels(&run("EVAL \"return 1\" 1 us|", &values, &keys)),
            ["user:1"]
        );
        assert!(
            run("EVAL \"return 1\" 1 user:1 us|", &values, &keys)
                .items
                .is_empty()
        );
        assert!(
            run("EVAL \"return 1\" 0 us|", &values, &keys)
                .items
                .is_empty()
        );
        assert_eq!(labels(&run("FCALL f 1 us|", &values, &keys)), ["user:1"]);
    }

    #[test]
    fn numkeys_is_checked() {
        let found = |text: &str| -> Vec<String> {
            diagnostics(text, bundled(), DiagnosticsOptions::default())
                .into_iter()
                .map(|d| d.message)
                .collect()
        };
        assert_eq!(
            found("EVAL \"return 1\" x k"),
            ["numkeys must be a whole number, not x"]
        );
        assert_eq!(
            found("EVAL \"return 1\" 3 a b"),
            ["numkeys is 3, but only 2 arguments follow"]
        );
        assert_eq!(
            found("FCALL f 2 a"),
            ["numkeys is 2, but only 1 argument follows"]
        );
        assert_eq!(
            found("EVAL \"return 1\" -1"),
            ["numkeys cannot be negative"]
        );
        assert!(found("EVAL \"return 1\" 1 a b").is_empty());
        assert!(found("EVAL \"return 1\" 0").is_empty());
        assert!(found("EVAL \"${1:x}\" ${2:1} ${3:key}").is_empty());
        let d = &diagnostics(
            "PING\nEVAL \"return 1\" 9",
            bundled(),
            DiagnosticsOptions::default(),
        )[0];
        assert_eq!((d.line, d.start, d.end), (2, 21, 22));
    }

    #[test]
    fn function_names_load_lazily_and_complete() {
        let values = ValueCatalog::default();
        let keys = RedisKeyIndex::default();
        assert!(run("FCALL my|", &values, &keys).items.is_empty());
        assert_eq!(
            values.take_queued(),
            Some(ValueRequest::Detail(DetailRequest::Functions))
        );
        values.set_functions(FunctionNames {
            functions: vec![
                ("myfunc".into(), "mylib".into()),
                ("other".into(), "mylib".into()),
            ],
            libraries: vec!["mylib".into()],
        });
        let out = run("FCALL my|", &values, &keys);
        assert_eq!(labels(&out), ["myfunc"]);
        assert_eq!(out.items[0].detail, "function in library mylib");
        assert_eq!(
            labels(&run("FCALL_RO |", &values, &keys)),
            ["myfunc", "other"]
        );
        assert_eq!(labels(&run("FUNCTION DELETE |", &values, &keys)), ["mylib"]);
        // Not a function slot.
        assert!(run("FCALL myfunc 0 |", &values, &keys).items.is_empty());
        // A refusal is not asked again.
        let refused = ValueCatalog::default();
        refused.mark_functions_denied();
        assert!(run("FCALL |", &refused, &keys).items.is_empty());
        assert!(refused.take_queued().is_none());
    }

    #[test]
    fn lua_bodies_complete_redis_calls_and_tables() {
        let values = ValueCatalog::default();
        let keys = RedisKeyIndex::default();
        let out = run("EVAL \"return redis.c|", &values, &keys);
        assert_eq!(labels(&out), ["redis.call("]);
        assert_eq!(out.items[0].replace_span, Some((13, 20)));
        assert_eq!(out.replace_start, 13);
        assert_eq!(
            labels(&run("EVAL \"return redis.p|", &values, &keys)),
            ["redis.pcall("]
        );
        assert_eq!(
            labels(&run("EVAL \"local k = KE|", &values, &keys)),
            ["KEYS["]
        );
        assert_eq!(
            labels(&run("EVAL \"return AR|\" 0", &values, &keys)),
            ["ARGV["]
        );
        // Command names inside redis.call('…'), in either quote style.
        let out = run("EVAL \"return redis.call('HGE|", &values, &keys);
        assert_eq!(labels(&out), ["HGET", "HGETALL", "HGETDEL", "HGETEX"]);
        assert_eq!(out.items[0].replace_span, Some((25, 28)));
        assert!(labels(&run("EVAL 'return redis.pcall(\"ZADD|", &values, &keys)).contains(&"ZADD"));
        assert!(labels(&run("EVAL \"return redis.call(\\\"GE|", &values, &keys)).contains(&"GET"));
        // A library offers register_function, EVAL does not.
        assert_eq!(
            labels(&run(
                "FUNCTION LOAD \"#!lua name=x\\nredis.reg|",
                &values,
                &keys
            )),
            ["redis.register_function("]
        );
        assert!(run("EVAL \"redis.reg|", &values, &keys).items.is_empty());
        assert_eq!(
            labels(&run("FUNCTION LOAD REPLACE \"redis.reg|", &values, &keys)),
            ["redis.register_function("]
        );
        // Whitespace and numbers offer nothing; outside the body the usual
        // slots apply.
        assert!(run("EVAL \"return |", &values, &keys).items.is_empty());
        assert!(
            run("EVAL \"return KEYS[1|", &values, &keys)
                .items
                .is_empty()
        );
        assert!(
            run("EVAL \"return 1\" |", &values, &keys)
                .reason
                .contains("numkeys")
        );
    }

    #[test]
    fn a_script_line_highlights_as_one_string() {
        let line = "EVAL \"return redis.call('GET', KEYS[1])\" 1 user:1";
        let tokens = classify_line(line, bundled());
        let kinds: Vec<_> = tokens.iter().map(|t| t.kind).collect();
        assert_eq!(kinds[0], RedisTokenKind::Command);
        assert_eq!(kinds[1], RedisTokenKind::String);
        assert_eq!(
            &line[tokens[1].start..tokens[1].end],
            "\"return redis.call('GET', KEYS[1])\""
        );
        assert_eq!(kinds[2], RedisTokenKind::Number);
        assert_eq!(kinds[3], RedisTokenKind::Key);
    }

    #[test]
    fn script_templates_are_valid_one_line_commands() {
        for (label, _, body) in SCRIPT_TEMPLATES {
            assert!(!body.contains('\n'), "{label}");
            assert!(
                super::super::templates::is_redis_snippet(bundled(), body),
                "{label} is not a clean Redis command line"
            );
        }
        let labels: Vec<_> = super::super::templates::matching_templates("f")
            .map(|(l, _, _)| *l)
            .collect();
        assert!(labels.contains(&"function-load-library") && labels.contains(&"fcall-function"));
    }
}
