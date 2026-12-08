//! Redis developer tools in the command editor, end to end over the bundled
//! vocabulary: completion of what is inside a key (hash fields, set and
//! sorted-set members, stream entry IDs, JSON paths), the key hover target,
//! and Lua / function authoring help for `EVAL`, `FCALL` and
//! `FUNCTION LOAD`.
//!
//! Gated like every suite file: it only compiles when
//! `SQLLY_INTELLISENSE_SUITE` is set.
#![cfg(intellisense_full_suite)]

use sqlly_intel::intellisense_verify::*;
use sqlly_intel::redis_complete::{
    ContentKind, DetailRequest, DiagnosticsOptions, FunctionNames, ValueCatalog, ValueRequest,
    bundled, diagnostics, key_hover_target, signature_help_at, written_keys,
};

fn options(values: &ValueCatalog) -> sqlly_intel::redis_complete::CompletionOptions<'_> {
    sqlly_intel::redis_complete::CompletionOptions {
        values,
        ..Default::default()
    }
}

// --- inside a key ----------------------------------------------------------

#[test]
fn hash_field_slots_offer_the_keys_own_fields() {
    let values = ValueCatalog::new();
    let c = redis_complete_at("HGET user:1 {cursor}", options(&values));
    assert!(
        redis_labels(&c).is_empty(),
        "nothing before the lookup answers"
    );
    assert_eq!(
        values.take_queued(),
        Some(ValueRequest::Detail(DetailRequest::Contents {
            database: "0".into(),
            key: "user:1".into(),
            kind: ContentKind::HashField,
        }))
    );
    values.set_contents(
        "0",
        "user:1",
        ContentKind::HashField,
        vec!["name".into(), "email".into()],
    );
    for line in [
        "HGET user:1 {cursor}",
        "HMGET user:1 name {cursor}",
        "HDEL user:1 {cursor}",
        "HEXISTS user:1 {cursor}",
        "HSTRLEN user:1 {cursor}",
        "HINCRBY user:1 {cursor}",
    ] {
        let c = redis_complete_at(line, options(&values));
        assert_eq!(redis_labels(&c), vec!["email", "name"], "{line}");
    }
    // The value of HSET and the increment of HINCRBY are not fields.
    let c = redis_complete_at("HSET user:1 name {cursor}", options(&values));
    assert!(redis_labels(&c).is_empty());
}

#[test]
fn set_and_sorted_set_member_slots_offer_members() {
    let values = ValueCatalog::new();
    values.set_contents(
        "0",
        "tags",
        ContentKind::SetMember,
        vec!["red".into(), "blue".into()],
    );
    values.set_contents(
        "0",
        "board",
        ContentKind::ZsetMember,
        vec!["ada".into(), "bob".into()],
    );
    for line in [
        "SISMEMBER tags {cursor}",
        "SREM tags {cursor}",
        "SMOVE tags other {cursor}",
    ] {
        let c = redis_complete_at(line, options(&values));
        assert_eq!(redis_labels(&c), vec!["blue", "red"], "{line}");
    }
    for line in [
        "ZSCORE board {cursor}",
        "ZREM board {cursor}",
        "ZRANK board {cursor}",
        "ZINCRBY board 1 {cursor}",
    ] {
        let c = redis_complete_at(line, options(&values));
        assert_eq!(redis_labels(&c), vec!["ada", "bob"], "{line}");
    }
    let c = redis_complete_at("SADD tags {cursor}", options(&values));
    assert!(
        redis_labels(&c).is_empty(),
        "adding an existing member does nothing"
    );
}

#[test]
fn stream_and_json_slots_offer_ids_and_paths() {
    let values = ValueCatalog::new();
    values.set_contents(
        "0",
        "events",
        ContentKind::StreamId,
        vec!["5-0".into(), "4-0".into()],
    );
    let c = redis_complete_at("XRANGE events {cursor}", options(&values));
    assert_eq!(redis_labels(&c), vec!["-", "4-0", "5-0"]);
    let c = redis_complete_at("XREVRANGE events {cursor}", options(&values));
    assert_eq!(redis_labels(&c)[0], "+");
    let c = redis_complete_at("XACK events g {cursor}", options(&values));
    assert_eq!(redis_labels(&c), vec!["4-0", "5-0"]);
    values.set_contents(
        "0",
        "doc",
        ContentKind::JsonPath,
        vec!["$.name".into(), "$.address".into(), "$.address.city".into()],
    );
    let c = redis_complete_at("JSON.GET doc $.a{cursor}", options(&values));
    assert_eq!(redis_labels(&c), vec!["$.address", "$.address.city"]);
}

#[test]
fn a_write_forgets_the_contents_of_the_keys_it_names() {
    let written = written_keys("HSET user:1 a 1\nGET other\nZADD board 1 x", bundled());
    assert_eq!(written.keys, vec!["user:1", "board"]);
    assert!(!written.everything);
}

// --- key hover -------------------------------------------------------------

#[test]
fn the_key_hover_finds_key_words_only() {
    let line = "HGET user:1 name";
    assert_eq!(
        key_hover_target(line, 7, bundled()).map(|(k, _)| k),
        Some("user:1".to_string())
    );
    assert_eq!(key_hover_target(line, 14, bundled()), None);
}

// --- scripting -------------------------------------------------------------

#[test]
fn eval_signature_help_names_keys_and_argv() {
    let text = "EVAL \"return 1\" 2 a b c";
    let help = signature_help_at(text, text.len() - 1, bundled()).expect("help");
    let active = help.active_parameter.expect("active");
    assert_eq!(help.parameters[active], "ARGV[1]");
}

#[test]
fn eval_numkeys_is_checked_while_typing() {
    let found = diagnostics(
        "EVAL \"return 1\" 2 onlyone",
        bundled(),
        DiagnosticsOptions::default(),
    );
    assert_eq!(found.len(), 1);
    assert!(
        found[0].message.contains("numkeys is 2"),
        "{}",
        found[0].message
    );
}

#[test]
fn fcall_completes_function_names_from_function_list() {
    let values = ValueCatalog::new();
    values.set_functions(FunctionNames {
        functions: vec![("greet".into(), "hello".into())],
        libraries: vec!["hello".into()],
    });
    let c = redis_complete_at("FCALL g{cursor}", options(&values));
    assert_eq!(redis_labels(&c), vec!["greet"]);
    let c = redis_complete_at("FUNCTION DELETE {cursor}", options(&values));
    assert_eq!(redis_labels(&c), vec!["hello"]);
}

#[test]
fn lua_bodies_complete_redis_calls_and_command_names() {
    let values = ValueCatalog::new();
    let c = redis_complete_at("EVAL \"return redis.ca{cursor}", options(&values));
    assert_eq!(redis_labels(&c), vec!["redis.call("]);
    let c = redis_complete_at(
        "EVAL \"return redis.call('INCRBYF{cursor}",
        options(&values),
    );
    assert_eq!(redis_labels(&c), vec!["INCRBYFLOAT"]);
    let c = redis_complete_at("function-l{cursor}", options(&values));
    assert!(redis_labels(&c).contains(&"function-load-library".to_string()));
}
