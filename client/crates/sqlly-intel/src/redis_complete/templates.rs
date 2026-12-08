//! Command templates: fill-in forms for the commands whose syntax is
//! easy to get wrong, and the user's saved snippets that are Redis
//! commands. Both are offered only at the start of a command line, after
//! the plain command names, so typing a command name alone is unchanged.

use super::complete::starts_with_ci;
use super::diagnostics::{DiagnosticsOptions, RedisDiagnosticSeverity, diagnostics};
use super::vocabulary::CommandVocabulary;
use crate::intellisense::{CompletionItem, CompletionKind, CompletionSource};

/// Where templates rank: under every command name (they start at 100
/// less a small group rank) so they sit at the end of the popup.
const TEMPLATE_SCORE: i32 = 20;

/// Label, what it writes, and the command with its placeholders.
/// One line each: a Redis script is one command per line.
const TEMPLATES: &[(&str, &str, &str)] = &[
    (
        "set-with-ttl",
        "SET with an expiry in seconds",
        "SET ${1:key} ${2:value} EX ${3:3600}",
    ),
    (
        "getex-refresh",
        "GETEX: read a key and extend its expiry",
        "GETEX ${1:key} EX ${2:3600}",
    ),
    (
        "scan-match",
        "SCAN one page of the keys matching a pattern",
        "SCAN ${1:0} MATCH ${2:pattern} COUNT ${3:1000}",
    ),
    (
        "xadd-entry",
        "XADD a stream entry with a server-generated id",
        "XADD ${1:stream} * ${2:field} ${3:value}",
    ),
    (
        "xrange-recent",
        "XRANGE the last hundred entries of a stream",
        "XRANGE ${1:stream} - + COUNT ${2:100}",
    ),
    (
        "xgroup-create",
        "XGROUP CREATE a consumer group at the end of a stream",
        "XGROUP CREATE ${1:stream} ${2:group} $ MKSTREAM",
    ),
    (
        "xreadgroup-new",
        "XREADGROUP the entries no consumer has read yet",
        "XREADGROUP GROUP ${1:group} ${2:consumer} COUNT ${3:100} STREAMS ${4:stream} >",
    ),
    (
        "json-set-root",
        "JSON.SET replaces the whole document at the root path",
        "JSON.SET ${1:key} $ ${2:json}",
    ),
    (
        "json-get-path",
        "JSON.GET one path of a document",
        "JSON.GET ${1:key} ${2:$.field}",
    ),
    (
        "ts-add-sample",
        "TS.ADD a sample with a server timestamp",
        "TS.ADD ${1:key} * ${2:value}",
    ),
    (
        "ft-create-hash-index",
        "FT.CREATE a text index over hash keys with a prefix",
        "FT.CREATE ${1:index} ON HASH PREFIX 1 ${2:prefix:} SCHEMA ${3:field} TEXT",
    ),
    (
        "ft-search-field",
        "FT.SEARCH an index for a field value",
        "FT.SEARCH ${1:index} ${2:@field:value} RETURN 1 ${3:field}",
    ),
    (
        "geosearch-radius",
        "GEOSEARCH the members within a radius of a point",
        "GEOSEARCH ${1:key} FROMLONLAT ${2:longitude} ${3:latitude} BYRADIUS ${4:10} km WITHDIST",
    ),
    (
        "object-encoding",
        "OBJECT ENCODING: how Redis stores a key (listpack, hashtable, …)",
        "OBJECT ENCODING ${1:key}",
    ),
    (
        "object-freq",
        "OBJECT FREQ: a key's access frequency (needs an LFU maxmemory-policy)",
        "OBJECT FREQ ${1:key}",
    ),
    (
        "memory-usage",
        "MEMORY USAGE of a key, sampling every nested value",
        "MEMORY USAGE ${1:key} SAMPLES 0",
    ),
    (
        "expire-if-none",
        "EXPIRE only a key that has no expiry yet",
        "EXPIRE ${1:key} ${2:3600} NX",
    ),
    (
        "expire-extend",
        "EXPIRE only when it lengthens the current expiry",
        "EXPIRE ${1:key} ${2:3600} GT",
    ),
    (
        "scan-type",
        "SCAN one page of the keys of one type matching a pattern",
        "SCAN ${1:0} MATCH ${2:pattern} COUNT ${3:1000} TYPE ${4:hash}",
    ),
    (
        "xadd-capped",
        "XADD an entry and trim the stream to about N entries",
        "XADD ${1:stream} MAXLEN ~ ${2:10000} * ${3:field} ${4:value}",
    ),
    (
        "multi-field-hset",
        "HSET several fields of a hash at once",
        "HSET ${1:key} ${2:field1} ${3:value1} ${4:field2} ${5:value2}",
    ),
    (
        "zadd-gt-ch",
        "ZADD only raising scores, counting changed members",
        "ZADD ${1:key} GT CH ${2:score} ${3:member}",
    ),
    (
        "set-lock",
        "SET a lock key only if it is free, expiring in milliseconds",
        "SET ${1:lock:name} ${2:token} NX PX ${3:30000}",
    ),
    (
        "client-list-normal",
        "CLIENT LIST the normal client connections (no replicas or pub/sub)",
        "CLIENT LIST TYPE normal",
    ),
    (
        "config-set",
        "CONFIG SET one parameter",
        "CONFIG SET ${1:parameter} ${2:value}",
    ),
    (
        "acl-setuser",
        "ACL SETUSER a new user with a password and a key pattern",
        "ACL SETUSER ${1:username} ON >${2:password} ~${3:pattern:*} +@all -@dangerous",
    ),
];

/// The templates whose label starts with `prefix`.
pub fn matching_templates(
    prefix: &str,
) -> impl Iterator<Item = &'static (&'static str, &'static str, &'static str)> {
    TEMPLATES
        .iter()
        .chain(super::scripting::SCRIPT_TEMPLATES)
        .filter(move |(label, _, _)| starts_with_ci(label, prefix))
}

/// Whether a saved snippet belongs on a Redis tab: its first word is a
/// command the vocabulary knows and its first line passes the command
/// checker. The word alone is not enough, since SQL and Redis share
/// `SELECT`, `SET`, `EXPIRE` and more; a saved `SELECT TOP 10 …` fails
/// the argument count of Redis's `SELECT`, so SQL snippets stay out of
/// a Redis popup without a separate setting.
pub fn is_redis_snippet(vocabulary: &CommandVocabulary, body: &str) -> bool {
    let first_line = body.lines().next().unwrap_or_default();
    let first = first_line
        .trim_start()
        .split(|c: char| c.is_whitespace())
        .next()
        .unwrap_or_default();
    if first.is_empty() || vocabulary.get(&first.to_ascii_uppercase()).is_none() {
        return false;
    }
    !diagnostics(first_line, vocabulary, DiagnosticsOptions::default())
        .iter()
        .any(|found| found.severity == RedisDiagnosticSeverity::Error)
}

/// The snippet items to offer at the start of a command line: the
/// templates, then the saved snippets that are Redis commands.
pub fn snippet_items(
    vocabulary: &CommandVocabulary,
    snippets: &[(String, String)],
    prefix: &str,
    span: (usize, usize),
) -> Vec<CompletionItem> {
    let mut out = Vec::new();
    for (label, detail, body) in matching_templates(prefix) {
        out.push(CompletionItem {
            label: (*label).to_string(),
            insert_text: (*body).to_string(),
            kind: CompletionKind::Snippet,
            source: CompletionSource::Builtin,
            score: TEMPLATE_SCORE,
            detail: (*detail).to_string(),
            replace_span: Some(span),
        });
    }
    for (label, body) in snippets {
        if starts_with_ci(label, prefix) && is_redis_snippet(vocabulary, body) {
            out.push(CompletionItem {
                label: label.clone(),
                insert_text: body.clone(),
                kind: CompletionKind::Snippet,
                source: CompletionSource::Snippet,
                score: TEMPLATE_SCORE,
                detail: body.clone(),
                replace_span: Some(span),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::vocabulary::VocabularySource;
    use super::*;

    fn vocabulary() -> CommandVocabulary {
        super::super::bundled().clone()
    }

    #[test]
    fn templates_match_their_prefix_case_insensitively() {
        let labels: Vec<_> = matching_templates("XGROUP").map(|(l, _, _)| *l).collect();
        assert_eq!(labels, ["xgroup-create"]);
        assert!(matching_templates("zzz").next().is_none());
    }

    #[test]
    fn every_template_starts_with_a_command_the_vocabulary_knows() {
        let vocabulary = vocabulary();
        for (label, _, body) in TEMPLATES
            .iter()
            .chain(crate::redis_complete::scripting::SCRIPT_TEMPLATES)
        {
            assert!(
                is_redis_snippet(&vocabulary, body),
                "{label} does not start with a known command"
            );
            assert!(!body.contains('\n'), "{label} must stay on one line");
        }
    }

    /// A template with each placeholder replaced by its default (`x` when
    /// it has none), as the user would run it untouched.
    fn filled(body: &str) -> String {
        let mut out = String::new();
        let mut rest = body;
        while let Some(at) = rest.find("${") {
            out.push_str(&rest[..at]);
            let inner = &rest[at + 2..];
            let end = inner.find('}').expect("closed placeholder");
            let placeholder = &inner[..end];
            out.push_str(match placeholder.split_once(':') {
                Some((_, default)) if !default.is_empty() => default,
                _ => "x",
            });
            rest = &inner[end + 1..];
        }
        out.push_str(rest);
        out
    }

    #[test]
    fn every_template_passes_the_command_checks_as_inserted() {
        let vocabulary = vocabulary();
        for (label, _, body) in TEMPLATES
            .iter()
            .chain(crate::redis_complete::scripting::SCRIPT_TEMPLATES)
        {
            let line = filled(body);
            let found = diagnostics(&line, &vocabulary, DiagnosticsOptions::default());
            assert!(found.is_empty(), "{label}: {line} -> {found:?}");
        }
        assert_eq!(filled("A ${1:k} ${2} ${3:$.f}"), "A k x $.f");
    }

    #[test]
    fn templates_keep_their_arguments_in_the_documented_order() {
        let body = |label: &str| {
            TEMPLATES
                .iter()
                .find(|(l, _, _)| *l == label)
                .map(|(_, _, b)| *b)
                .expect("template exists")
        };
        // GEOSEARCH FROMLONLAT takes the longitude first.
        assert!(body("geosearch-radius").contains("FROMLONLAT ${2:longitude} ${3:latitude}"));
        // RETURN counts the field names that follow it.
        assert!(body("ft-search-field").ends_with("RETURN 1 ${3:field}"));
        // SUBSCRIBE blocks the connection; the editor never runs it.
        assert!(
            TEMPLATES
                .iter()
                .all(|(_, _, b)| !b.starts_with("SUBSCRIBE"))
        );
    }

    #[test]
    fn only_saved_snippets_that_are_redis_commands_are_offered() {
        let vocabulary = vocabulary();
        let snippets = vec![
            (
                "my-scan".to_string(),
                "SCAN 0 MATCH ${1:pattern} COUNT 1000".to_string(),
            ),
            (
                "select-top".to_string(),
                "SELECT TOP 10 * FROM ${1:table}".to_string(),
            ), // SELECT is a Redis command too; the argument count rules it out.
            (
                "insert-row".to_string(),
                "INSERT INTO ${1:table} VALUES (1)".to_string(),
            ),
            ("lower".to_string(), "get ${1:key}".to_string()),
        ];
        let items = snippet_items(&vocabulary, &snippets, "", (0, 0));
        let saved: Vec<_> = items
            .iter()
            .filter(|item| item.source == CompletionSource::Snippet)
            .map(|item| item.label.as_str())
            .collect();
        assert_eq!(saved, ["my-scan", "lower"]);
        assert_eq!(items[0].kind, CompletionKind::Snippet);
        assert!(items.iter().all(|item| item.score == TEMPLATE_SCORE));
    }

    #[test]
    fn a_vocabulary_without_commands_never_offers_a_saved_snippet() {
        let vocabulary = CommandVocabulary {
            commands: Default::default(),
            source: VocabularySource::Bundled,
        };
        let snippets = vec![("s".to_string(), "SET a b".to_string())];
        assert!(
            snippet_items(&vocabulary, &snippets, "", (0, 0))
                .iter()
                .all(|item| item.source == CompletionSource::Builtin)
        );
    }
}
