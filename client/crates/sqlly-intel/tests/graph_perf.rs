//! Performance guardrails for the graph language features (features 1-5):
//! site scanning (what the highlighter and lint run per edit), caret-local
//! graph completion (per keystroke), and grammar + lint over a whole script.
//!
//! Same contract as `perf_smoke.rs`: correctness at scale first, then a
//! deliberately loose wall-clock ceiling that only an algorithmic blow-up
//! (quadratic scans, per-keystroke whole-document parses) can trip, plus a
//! doubling check so a super-linear scan fails even on a fast machine. The
//! measured times are printed for the CI log.

use std::time::{Duration, Instant};

use sqlly_intel::graph::diagnostics::grammar_diagnostics;
use sqlly_intel::graph::intellisense::{GraphCompletionInput, complete_graph};
use sqlly_intel::graph::lint::{LintOptions, lint};
use sqlly_intel::graph::sites::{Host, find_graph_sites, site_at};
use sqlly_lang::graph::model::sample_social_graph;
use sqlly_lang::sqlmodel::Dialect;

const PG: Host = Host::Sql(Dialect::Postgres);

/// `statements` statements, one in ten a graph query, the rest ordinary
/// SQL with strings, comments and dollar quotes the scanners must skip.
fn script(statements: usize) -> String {
    let mut s = String::new();
    for i in 0..statements {
        match i % 10 {
            0 => s.push_str(&format!(
                "SELECT a_name FROM GRAPH_TABLE (social MATCH (a IS Person)-[k IS Knows]->(b IS Person)-[w IS WorksAt]->(c IS Company) WHERE a.age > {i} COLUMNS (a.name AS a_name, k.since, b.id, w.role, c.name)) g;\n"
            )),
            1 => s.push_str(&format!(
                "SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:Knows]->(b) WHERE b.age > {i} RETURN a.name, b.name $$) AS (a agtype, b agtype);\n"
            )),
            2 => s.push_str("-- a comment with GRAPH_TABLE( and MATCH ( inside\n/* and a block: cypher('x', $$ */\n"),
            _ => s.push_str(&format!(
                "SELECT o.id, o.total, c.name FROM orders o JOIN customers c ON c.id = o.customer_id WHERE o.note <> 'match (x)' AND o.id > {i};\n"
            )),
        }
    }
    s
}

fn time<T>(mut f: impl FnMut() -> T) -> (T, Duration) {
    let start = Instant::now();
    let out = f();
    (out, start.elapsed())
}

#[test]
fn site_scan_is_linear_and_complete() {
    let small = script(2_000);
    let large = script(4_000);
    let (sites_small, t_small) = time(|| find_graph_sites(&small, PG));
    let (sites_large, t_large) = time(|| find_graph_sites(&large, PG));
    // One GRAPH_TABLE and one cypher() per ten statements; comments and
    // string literals never produce sites.
    assert_eq!(sites_small.len(), 400);
    assert_eq!(sites_large.len(), 800);
    println!(
        "graph-perf: site scan {} KB in {t_small:?}, {} KB in {t_large:?}",
        small.len() / 1024,
        large.len() / 1024
    );
    assert!(
        t_large < Duration::from_secs(10),
        "site scan took {t_large:?}"
    );
    // Doubling the input must not quadruple the time (with slack for
    // jitter on tiny absolute numbers).
    assert!(
        t_large <= t_small * 4 + Duration::from_millis(50),
        "site scan looks super-linear: {t_small:?} -> {t_large:?}"
    );
}

#[test]
fn caret_completion_stays_local() {
    let mut text = script(3_000);
    text.push_str("SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[e IS ");
    let graphs = [sample_social_graph()];
    let input = GraphCompletionInput {
        graphs: &graphs,
        host: PG,
    };
    let iterations = 50;
    let (last, elapsed) = time(|| {
        let mut last = None;
        for _ in 0..iterations {
            last = complete_graph(&text, text.len(), input);
        }
        last
    });
    let labels: Vec<String> = last.unwrap().items.into_iter().map(|i| i.label).collect();
    assert_eq!(labels, vec!["Knows", "Likes", "WorksAt"]);
    let per_call = elapsed / iterations;
    println!(
        "graph-perf: edge-label completion in a {} KB script: {per_call:?} per keystroke",
        text.len() / 1024
    );
    assert!(
        per_call < Duration::from_millis(500),
        "completion took {per_call:?} per call"
    );
    // Outside graph text the answer is a fast `None`.
    let plain = text.find("FROM orders").unwrap();
    let (none, t) = time(|| site_at(&text, plain, PG));
    assert!(none.is_none());
    assert!(t < Duration::from_millis(500), "site_at took {t:?}");
}

#[test]
fn whole_script_grammar_and_lint() {
    let text = script(3_000);
    let graphs = [sample_social_graph()];
    let (diags, t_grammar) = time(|| grammar_diagnostics(&text, PG, None));
    assert!(diags.is_empty(), "{:?}", &diags[..diags.len().min(3)]);
    let (lints, t_lint) = time(|| lint(&text, PG, &graphs, LintOptions::default()));
    assert!(lints.is_empty(), "{:?}", &lints[..lints.len().min(3)]);
    println!(
        "graph-perf: grammar {t_grammar:?}, lint {t_lint:?} over {} KB",
        text.len() / 1024
    );
    assert!(t_grammar < Duration::from_secs(10));
    assert!(t_lint < Duration::from_secs(10));
}

#[test]
fn long_patterns_do_not_blow_up() {
    // One pattern with 400 hops: hop/variable lookups must not go cubic.
    let mut pattern = String::from("(v0 IS Person)");
    for i in 1..=400 {
        pattern.push_str(&format!("-[e{i} IS Knows]->(v{i} IS Person)"));
    }
    let cols: Vec<String> = (0..=400).map(|i| format!("v{i}.id")).collect();
    let edges: Vec<String> = (1..=400).map(|i| format!("e{i}.since")).collect();
    let text = format!(
        "SELECT * FROM GRAPH_TABLE (social MATCH {pattern} COLUMNS ({}, {})) g",
        cols.join(", "),
        edges.join(", ")
    );
    let graphs = [sample_social_graph()];
    let (lints, t) = time(|| lint(&text, PG, &graphs, LintOptions::default()));
    assert!(lints.is_empty(), "{:?}", &lints[..lints.len().min(3)]);
    let caret = text.find("-[e400 IS ").unwrap() + "-[e400 IS ".len();
    let (c, t2) = time(|| {
        complete_graph(
            &text,
            caret,
            GraphCompletionInput {
                graphs: &graphs,
                host: PG,
            },
        )
    });
    assert!(c.is_some());
    println!("graph-perf: 400-hop pattern lint {t:?}, completion {t2:?}");
    assert!(t < Duration::from_secs(10));
    assert!(t2 < Duration::from_secs(5));
}
