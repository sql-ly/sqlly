//! Redis command IntelliSense, end to end over the bundled vocabulary.
//!
//! Redis completion has no schema snapshot behind it: everything comes from
//! the command vocabulary and the lists the connected server answers. These
//! tests pin the behaviours a Redis tab relies on, so a change to the parser,
//! the vocabulary or the completion ranking shows up here as well as in the
//! crate's unit tests.
//!
//! Gated like every suite file: it only compiles when
//! `SQLLY_INTELLISENSE_SUITE` is set.
#![cfg(intellisense_full_suite)]

use sqlly_intel::intellisense_verify::*;
use sqlly_intel::redis_complete::{
    ACL_DENIED_DETAIL, AclRules, CommandBadge, DiagnosticsOptions, ValueSet,
};

fn options<'a>(
    values: &'a sqlly_intel::redis_complete::ValueCatalog,
) -> sqlly_intel::redis_complete::CompletionOptions<'a> {
    sqlly_intel::redis_complete::CompletionOptions {
        values,
        ..Default::default()
    }
}

fn contains<T: PartialEq>(items: &[T], want: T) -> bool {
    items.contains(&want)
}

// --- command names ---------------------------------------------------------

#[test]
fn command_names_complete_at_line_start() {
    let c = redis_complete_at("HSE{cursor}", Default::default());
    assert!(contains(&redis_labels(&c), "HSET".to_string()));
    assert!(contains(&redis_labels(&c), "HSETNX".to_string()));
    assert!(!contains(&redis_labels(&c), "GET".to_string()));
}

#[test]
fn module_commands_complete_and_document_like_core_commands() {
    let c = redis_complete_at("JSON.{cursor}", Default::default());
    for name in ["JSON.GET", "JSON.SET", "JSON.MGET"] {
        assert!(
            contains(&redis_labels(&c), name.to_string()),
            "{name} missing: {:?}",
            redis_labels(&c)
        );
    }
    let doc = redis_hover("JSON.{cursor}GET k $.name");
    assert_eq!(doc.name, "JSON.GET");
    assert!(!doc.summary.is_empty(), "JSON.GET has no summary");
    assert!(contains(&doc.badges, CommandBadge::ReadOnly));
}

#[test]
fn a_container_lists_its_subcommands() {
    let c = redis_complete_at("CONFIG {cursor}", Default::default());
    for sub in ["GET", "SET", "RESETSTAT"] {
        assert!(
            contains(&redis_labels(&c), sub.to_string()),
            "{sub} missing"
        );
    }
    let c = redis_complete_at("XINFO {cursor}", Default::default());
    assert!(contains(&redis_labels(&c), "GROUPS".to_string()));
}

#[test]
fn help_and_debug_commands_sort_last() {
    let c = redis_complete_at("CONFIG {cursor}", Default::default());
    let labels = redis_labels(&c);
    assert_eq!(labels.last().map(String::as_str), Some("HELP"));
    let c = redis_complete_at("FT.D{cursor}", Default::default());
    let labels = redis_labels(&c);
    let position = |want: &str| labels.iter().position(|l| l == want).expect(want);
    assert!(position("FT.DEBUG") > position("FT.DROPINDEX"));
    assert!(position("FT.DEBUG") > position("FT.DICTADD"));
}

// --- names the server answers ---------------------------------------------

#[test]
fn config_set_offers_the_servers_parameter_names() {
    let values = redis_values(&[(
        ValueSet::ConfigParameter,
        vec!["maxmemory".into(), "maxmemory-policy".into()],
    )]);
    let c = redis_complete_at("CONFIG GET {cursor}", options(&values));
    assert!(contains(&redis_labels(&c), "maxmemory".to_string()));
    let c = redis_complete_at("CONFIG SET {cursor}", options(&values));
    assert!(contains(&redis_labels(&c), "maxmemory-policy".to_string()));
}

#[test]
fn acl_commands_offer_the_users_and_categories() {
    let values = redis_values(&[
        (ValueSet::AclUser, vec!["default".into(), "reporter".into()]),
        (
            ValueSet::AclCategory,
            vec!["@read".into(), "@dangerous".into()],
        ),
    ]);
    let c = redis_complete_at("ACL GETUSER {cursor}", options(&values));
    assert!(contains(&redis_labels(&c), "reporter".to_string()));
    let c = redis_complete_at("ACL SETUSER alison {cursor}", options(&values));
    let labels = redis_labels(&c);
    assert!(contains(&labels, "@read".to_string()), "{labels:?}");
}

#[test]
fn select_offers_the_servers_database_numbers() {
    let values = redis_values(&[(ValueSet::Database, vec!["0".into(), "1".into(), "2".into()])]);
    let c = redis_complete_at("SELECT {cursor}", options(&values));
    assert_eq!(redis_labels(&c), vec!["0", "1", "2"]);
}

#[test]
fn a_key_prefix_offers_the_keys_a_scan_found() {
    let values = sqlly_intel::redis_complete::ValueCatalog::new();
    values.set_keys(
        "0",
        "us",
        vec![
            sqlly_intel::redis_complete::KnownKey {
                name: "user:1".into(),
                kind: "hash".into(),
            },
            sqlly_intel::redis_complete::KnownKey {
                name: "user:9".into(),
                kind: "string".into(),
            },
        ],
    );
    let c = redis_complete_at("GET us{cursor}", options(&values));
    assert_eq!(redis_labels(&c), vec!["user:1", "user:9"]);
}

#[test]
fn the_explorer_scan_still_fills_the_key_slot_of_the_tabs_database() {
    let values = sqlly_intel::redis_complete::ValueCatalog::new();
    let keys = redis_keys("3", &[("session:a", "string"), ("session:b", "hash")]);
    let opts = sqlly_intel::redis_complete::CompletionOptions {
        values: &values,
        database: "3",
        keys: &keys,
        ..Default::default()
    };
    let c = redis_complete_at("GET session{cursor}", opts);
    let labels = redis_labels(&c);
    assert!(contains(&labels, "session:a".to_string()));
    assert!(contains(&labels, "session:b".to_string()));
}

// --- permissions -----------------------------------------------------------

#[test]
fn a_command_the_acl_user_lacks_sinks_to_the_end_and_says_why() {
    let values = sqlly_intel::redis_complete::ValueCatalog::new();
    values.set_acl_rules(AclRules::new(vec!["-@dangerous".into()]));
    let c = redis_complete_at("FLUSH{cursor}", options(&values));
    let mut denied = redis_denied_labels(&c);
    denied.sort();
    assert_eq!(denied, vec!["FLUSHALL", "FLUSHDB"]);
    let last = c.items.last().expect("items");
    assert_eq!(
        last.detail, ACL_DENIED_DETAIL,
        "a denied command sorts last"
    );
}

// --- warnings while typing -------------------------------------------------

#[test]
fn broken_command_lines_are_reported_and_the_caret_line_is_spared() {
    let text = "SET k\nNOFUNC a b\nGET\nFLUSHALL ASYNC\nHGETALL k extra\n";
    let problems = redis_problems(text, DiagnosticsOptions::default());
    assert!(
        problems
            .iter()
            .any(|(line, message)| line == &1 && message.contains("at least 2 arguments")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|(line, message)| line == &2 && message.contains("NOFUNC")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|(line, message)| line == &3 && message.contains("exactly 1 argument")),
        "{problems:?}"
    );
    assert!(problems.iter().all(|(line, _)| line != &4), "{problems:?}");
    assert!(
        problems
            .iter()
            .any(|(line, message)| line == &5 && message.contains("exactly 1 argument")),
        "{problems:?}"
    );

    let spared = redis_problems(
        text,
        DiagnosticsOptions {
            caret_line: Some(2),
            ..Default::default()
        },
    );
    assert!(spared.iter().all(|(line, _)| line != &2), "{spared:?}");
}

#[test]
fn cluster_refusals_are_flagged_for_cluster_connections() {
    let text = "KEYS *\nSELECT 2\nSCAN 0\nMSET a 1 b 2\n";
    let problems = redis_problems(
        text,
        DiagnosticsOptions {
            cluster: true,
            ..Default::default()
        },
    );
    assert!(
        problems.iter().any(|(l, m)| l == &1 && m.contains("KEYS")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|(l, m)| l == &2 && m.contains("SELECT")),
        "{problems:?}"
    );
    assert!(
        problems.iter().any(|(l, m)| l == &3 && m.contains("SCAN")),
        "{problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|(l, m)| l == &4 && m.contains("hash slots")),
        "{problems:?}"
    );
}

#[test]
fn a_denied_command_is_warned_not_errored() {
    let values = sqlly_intel::redis_complete::ValueCatalog::new();
    values.set_acl_rules(AclRules::new(vec!["-@dangerous".into()]));
    let rules = values.acl_rules().expect("rules");
    let messages = redis_warning_messages(
        "FLUSHALL\n",
        DiagnosticsOptions {
            acl: Some(rules),
            ..Default::default()
        },
    );
    assert!(messages[0].contains("FLUSHALL"), "{messages:?}");
}

// --- hover and signature help ---------------------------------------------

#[test]
fn hover_labels_read_only_admin_and_destructive_commands() {
    let doc = redis_hover("CONFIG GE{cursor}T maxmemory");
    assert!(contains(&doc.badges, CommandBadge::ReadOnly));
    assert!(contains(&doc.badges, CommandBadge::Admin));
    let doc = redis_hover("FLUSH{cursor}ALL ASYNC");
    assert!(contains(&doc.badges, CommandBadge::Destructive));
    let doc = redis_hover("HS{cursor}ET k f v");
    assert!(contains(&doc.badges, CommandBadge::Write));
}

#[test]
fn signature_help_marks_a_nested_argument() {
    let help = redis_signature("ZRANGE k 0 -1 LIMIT 0 {cursor}");
    assert_eq!(help.active_parameter, Some(help.parameters.len() - 1));
    let (start, end) = help.parameter_ranges[help.parameters.len() - 1];
    assert_eq!(&help.label[start..end], "count");

    let help = redis_signature("CONFIG {cursor}");
    assert!(contains(&help.active_values, "GET".to_string()));
    assert!(contains(&help.active_values, "SET".to_string()));
}

// --- templates and snippets ------------------------------------------------

#[test]
fn templates_and_saved_redis_snippets_are_offered_but_sql_snippets_are_not() {
    let snippets = vec![
        ("my-template".to_string(), "HSET k f ${1:v}".to_string()),
        ("sql-top".to_string(), "SELECT TOP 10 * FROM t".to_string()),
    ];
    let opts = sqlly_intel::redis_complete::CompletionOptions {
        snippets: &snippets,
        ..Default::default()
    };
    let c = redis_complete_at("{cursor}", opts);
    let labels = redis_labels(&c);
    assert!(contains(&labels, "my-template".to_string()), "{labels:?}");
    assert!(!contains(&labels, "sql-top".to_string()), "{labels:?}");
    assert!(contains(&labels, "json-get-path".to_string()), "{labels:?}");

    let c = redis_complete_at("json-{cursor}", Default::default());
    assert!(contains(&redis_labels(&c), "json-set-root".to_string()));
}

#[test]
fn completion_offers_nothing_on_comments_json_and_unknown_commands() {
    for text in [
        "# a comment{cursor}",
        "{ \"a\": {cursor}",
        "SQLLY.KEYS *{cursor}",
    ] {
        let c = redis_complete_at(text, Default::default());
        assert!(
            c.items.is_empty(),
            "{text:?} offered {:?}",
            redis_labels(&c)
        );
    }
}
