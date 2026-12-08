//! Live PostgreSQL 19 (beta) check of the graph translators (features 15,
//! 16). Opt-in: every test returns immediately unless `SQLLY_GRAPH_PG_URL`
//! is set, so `cargo test` on a developer machine never touches a server.
//!
//! The VM stage runs it against a PostgreSQL 19 beta server (the VM's own
//! 19beta3 on port 5434, or the `sqlly-graph-pg19` container on the Mac):
//!
//! ```text
//! SQLLY_GRAPH_PG_URL=postgresql://postgres:sqlly@127.0.0.1:5434/graphdemo \
//! SQLLY_GRAPH_PSQL=$HOME/.sqlly-pg19/bin/psql \
//!   cargo test -p sqlly-intel --test graph_translate_live -- --nocapture
//! ```
//!
//! It drives `psql` (from `SQLLY_GRAPH_PSQL`, default `psql`) so it needs no
//! driver plumbing: it loads the demo fixtures into schemas `social` and
//! `org` (dropping them first), creates the two property graphs, and checks
//! that the converted and rewritten SQL returns the rows the demos promise.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_intel::graph::translate::cte::{
    FallbackOptions, lower_graph_tables, rewrite_recursive_cte,
};
use sqlly_intel::graph::translate::cypher::{CypherTarget, convert_cypher};
use sqlly_intel::graph::translate::parse_create_property_graphs;
use sqlly_lang::graph::{GraphDialect, PropertyGraph};
use sqlly_lang::sqlmodel::Dialect;
use std::io::Write;
use std::process::{Command, Stdio};

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/graph_translate");

fn url() -> Option<String> {
    std::env::var("SQLLY_GRAPH_PG_URL")
        .ok()
        .filter(|v| !v.is_empty())
}

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{DIR}/{name}"))
        .unwrap_or_else(|e| panic!("read {name}: {e}"))
        .replace("\r\n", "\n")
}

/// Run `sql` through psql; Ok(rows as `a|b` lines) or Err(stderr).
fn psql(url: &str, sql: &str) -> Result<Vec<String>, String> {
    let bin = std::env::var("SQLLY_GRAPH_PSQL").unwrap_or_else(|_| "psql".into());
    let mut child = Command::new(bin)
        .args([url, "-X", "-q", "-At", "-F", "|", "-v", "ON_ERROR_STOP=1"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn psql: {e}"))?;
    child
        .stdin
        .take()
        .ok_or("no stdin")?
        .write_all(sql.as_bytes())
        .map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into_owned());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

fn setup(url: &str) -> Vec<PropertyGraph> {
    let load = format!(
        "DROP SCHEMA IF EXISTS social CASCADE; CREATE SCHEMA social; SET search_path = social, public;\n{}\n\
         DROP SCHEMA IF EXISTS org CASCADE; CREATE SCHEMA org; SET search_path = org, public;\n{}\n\
         RESET search_path;\n{}\n{}\n",
        fixture("social.sql"),
        fixture("org.sql"),
        fixture("social_graph.sql"),
        fixture("org_graph.sql"),
    );
    psql(url, &load).expect("load fixtures and create the property graphs");
    let mut g = parse_create_property_graphs(&fixture("social_graph.sql"), Dialect::Postgres);
    g.extend(parse_create_property_graphs(
        &fixture("org_graph.sql"),
        Dialect::Postgres,
    ));
    g
}

#[test]
fn live_translators_match_the_demo_rows() {
    let Some(url) = url() else {
        return;
    };
    let graphs = setup(&url);

    // Feature 15: Cypher (plain and AGE) -> SQL/PGQ, run natively.
    let expected = vec!["Ken|4", "Barbara|3", "Edsger|2", "Claude|1", "Dennis|1"];
    for source in ["fof.cypher", "fof_age.sql"] {
        let c = convert_cypher(
            &fixture(source),
            CypherTarget::Pgq(GraphDialect::PgPgq),
            &graphs,
        )
        .expect("convert");
        let rows = psql(&url, &c.sql).unwrap_or_else(|e| panic!("{source}: {e}\n{}", c.sql));
        assert_eq!(rows, expected, "{source}:\n{}", c.sql);
    }

    // Feature 16: the hand-written CTE, the rewritten pattern (natively when
    // the server has path quantifiers) and the CTE fallback agree.
    let cte = psql(&url, &fixture("org_cte.sql")).expect("hand-written CTE");
    assert_eq!(cte.len(), 18);
    let pattern = rewrite_recursive_cte(&fixture("org_cte.sql"), &graphs, Dialect::Postgres)
        .expect("rewrite");
    match psql(&url, &pattern.sql) {
        Ok(rows) => assert_eq!(rows, cte, "{}", pattern.sql),
        Err(e) => assert!(
            e.contains("quantifier"),
            "the pattern failed for a reason other than missing quantifiers: {e}\n{}",
            pattern.sql
        ),
    }
    let lowered = lower_graph_tables(
        &pattern.sql,
        &graphs,
        Dialect::Postgres,
        FallbackOptions::default(),
    )
    .expect("lower");
    let rows = psql(&url, &lowered.sql).unwrap_or_else(|e| panic!("{e}\n{}", lowered.sql));
    assert_eq!(rows, cte, "{}", lowered.sql);

    // A single hop runs natively on 19 beta: Priya's three direct reports.
    let one_hop = "SELECT name FROM GRAPH_TABLE (org.chart
  MATCH (boss IS employee WHERE boss.name = 'Priya Nair')<-[IS reports_to]-(e IS employee)
  COLUMNS (e.name)) ORDER BY name";
    let native = psql(&url, one_hop).expect("one hop natively");
    let fallback = lower_graph_tables(
        one_hop,
        &graphs,
        Dialect::Postgres,
        FallbackOptions::default(),
    )
    .expect("lower one hop");
    assert_eq!(native.len(), 3);
    assert_eq!(psql(&url, &fallback.sql).expect("one hop as joins"), native);
}
