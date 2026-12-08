//! Graph keywords, functions and commands per [`GraphDialect`].
//!
//! These are deliberately NOT merged into the dialect lexer's reserved-word
//! tables (`sqllex::dialect_tables`) or the dialect-invariant tokenizer:
//! words like `edge`, `label`, `node` and `path` are common column names,
//! and reclassifying them would change how every existing parser and the
//! safety classifier see ordinary SQL. Instead the highlighter, completion
//! and formatter overlay these tables inside graph contexts
//! (`GRAPH_TABLE(…)`, `CREATE PROPERTY GRAPH`, `MATCH(…)`, `cypher(…)`).
//!
//! Lookups are allocation-free (stack case fold + hash set), like the
//! lexer's own tables, because the highlighter calls them per word.

use super::dialect::GraphDialect;
use std::collections::HashSet;
use std::sync::OnceLock;

/// ISO SQL/PGQ (PostgreSQL 19, Oracle 23ai, DuckPGQ).
const SQL_PGQ: &[&str] = &[
    "property",
    "graph",
    "graph_table",
    "match",
    "columns",
    "vertex",
    "edge",
    "node",
    "relationship",
    "tables",
    "key",
    "source",
    "destination",
    "references",
    "label",
    "labels",
    "properties",
    "no",
    "are",
    "all",
    "except",
    "is",
    "any",
    "shortest",
    "cheapest",
    "walk",
    "trail",
    "acyclic",
    "simple",
    "path",
    "paths",
    "one",
    "row",
    "per",
    "step",
    "keep",
    "group",
    "groups",
    "cost",
    "where",
    "default",
];

/// SQL Server graph extensions.
const SQLSERVER: &[&str] = &[
    "node",
    "edge",
    "match",
    "shortest_path",
    "last_node",
    "connection",
    "for",
    "path",
    "as",
    "and",
    "to",
];

/// openCypher (Apache AGE, FalkorDB).
const CYPHER: &[&str] = &[
    "match",
    "optional",
    "where",
    "return",
    "with",
    "unwind",
    "create",
    "merge",
    "delete",
    "detach",
    "set",
    "remove",
    "order",
    "by",
    "skip",
    "limit",
    "as",
    "distinct",
    "and",
    "or",
    "xor",
    "not",
    "in",
    "starts",
    "ends",
    "contains",
    "is",
    "null",
    "true",
    "false",
    "case",
    "when",
    "then",
    "else",
    "end",
    "call",
    "yield",
    "union",
    "all",
    "exists",
    "on",
    "asc",
    "ascending",
    "desc",
    "descending",
    "index",
    "for",
    "constraint",
    "unique",
];

const PG_PGQ_FUNCTIONS: &[&str] = &["vertex_id", "edge_id", "element_id", "path_length"];
const ORACLE_FUNCTIONS: &[&str] = &[
    "vertex_id",
    "edge_id",
    "element_number",
    "vertex_equal",
    "edge_equal",
    "is_source_of",
    "is_destination_of",
    "matchnum",
    "path_name",
];
const DUCKPGQ_FUNCTIONS: &[&str] = &[
    "element_id",
    "path_length",
    "vertices",
    "edges",
    "pagerank",
    "local_clustering_coefficient",
    "weakly_connected_component",
    "summarize_property_graph",
];
const SQLSERVER_FUNCTIONS: &[&str] = &[
    "object_id_from_node_id",
    "graph_id_from_node_id",
    "node_id_from_parts",
    "object_id_from_edge_id",
    "graph_id_from_edge_id",
    "edge_id_from_parts",
    "string_agg",
    "last_value",
    "count",
];
const AGE_FUNCTIONS: &[&str] = &[
    "cypher",
    "create_graph",
    "drop_graph",
    "create_vlabel",
    "create_elabel",
    "drop_label",
    "load_labels_from_file",
    "load_edges_from_file",
    "ag_catalog",
    "agtype",
];
const CYPHER_FUNCTIONS: &[&str] = &[
    "shortestpath",
    "allshortestpaths",
    "id",
    "labels",
    "type",
    "properties",
    "nodes",
    "relationships",
    "length",
    "startnode",
    "endnode",
    "keys",
    "size",
    "count",
    "collect",
    "head",
    "last",
    "coalesce",
    "tointeger",
    "tofloat",
    "tostring",
    "exists",
];

/// FalkorDB / RedisGraph module commands (uppercase, as typed in the
/// command editor).
pub const FALKORDB_COMMANDS: &[&str] = &[
    "GRAPH.QUERY",
    "GRAPH.RO_QUERY",
    "GRAPH.EXPLAIN",
    "GRAPH.PROFILE",
    "GRAPH.DELETE",
    "GRAPH.LIST",
    "GRAPH.CONFIG",
    "GRAPH.SLOWLOG",
    "GRAPH.CONSTRAINT",
    "GRAPH.COPY",
    "GRAPH.MEMORY",
    "GRAPH.INFO",
];

/// SQL Server graph pseudo-columns.
pub const SQLSERVER_PSEUDO_COLUMNS: &[&str] = &["$node_id", "$edge_id", "$from_id", "$to_id"];

const MAX_WORD: usize = 32;

/// Graph keywords for `dialect`, lowercase.
pub fn graph_keywords(dialect: GraphDialect) -> &'static [&'static str] {
    match dialect {
        GraphDialect::PgPgq | GraphDialect::OraclePgq | GraphDialect::DuckPgq => SQL_PGQ,
        GraphDialect::SqlServer => SQLSERVER,
        GraphDialect::PgAge | GraphDialect::FalkorDb => CYPHER,
    }
}

/// Graph-specific functions for `dialect`, lowercase. Cypher dialects get
/// the Cypher function set plus their host extras.
pub fn graph_functions(dialect: GraphDialect) -> Vec<&'static str> {
    let own: &[&str] = match dialect {
        GraphDialect::PgPgq => PG_PGQ_FUNCTIONS,
        GraphDialect::OraclePgq => ORACLE_FUNCTIONS,
        GraphDialect::DuckPgq => DUCKPGQ_FUNCTIONS,
        GraphDialect::SqlServer => SQLSERVER_FUNCTIONS,
        GraphDialect::PgAge => AGE_FUNCTIONS,
        GraphDialect::FalkorDb => &[],
    };
    let mut out: Vec<&'static str> = own.to_vec();
    if matches!(dialect, GraphDialect::PgAge | GraphDialect::FalkorDb) {
        out.extend_from_slice(CYPHER_FUNCTIONS);
    }
    out
}

fn sets() -> &'static [HashSet<&'static [u8]>; 3] {
    static SETS: OnceLock<[HashSet<&'static [u8]>; 3]> = OnceLock::new();
    SETS.get_or_init(|| {
        let set = |w: &'static [&'static str]| w.iter().map(|s| s.as_bytes()).collect();
        [set(SQL_PGQ), set(SQLSERVER), set(CYPHER)]
    })
}

/// Case-insensitive, allocation-free keyword test.
pub fn is_graph_keyword(word: &str, dialect: GraphDialect) -> bool {
    if word.len() > MAX_WORD {
        return false;
    }
    let mut buf = [0u8; MAX_WORD];
    for (d, b) in buf.iter_mut().zip(word.as_bytes()) {
        *d = b.to_ascii_lowercase();
    }
    let idx = match dialect {
        GraphDialect::PgPgq | GraphDialect::OraclePgq | GraphDialect::DuckPgq => 0,
        GraphDialect::SqlServer => 1,
        GraphDialect::PgAge | GraphDialect::FalkorDb => 2,
    };
    sets()[idx].contains(&buf[..word.len()])
}

/// True for a FalkorDB command name (case-insensitive).
pub fn is_falkordb_command(word: &str) -> bool {
    FALKORDB_COMMANDS
        .iter()
        .any(|c| c.eq_ignore_ascii_case(word))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tables_are_lowercase_and_short() {
        for t in [SQL_PGQ, SQLSERVER, CYPHER] {
            for w in t {
                assert_eq!(*w, w.to_ascii_lowercase());
                assert!(w.len() <= MAX_WORD);
            }
        }
        for d in GraphDialect::ALL {
            for f in graph_functions(d) {
                assert_eq!(f, f.to_ascii_lowercase());
            }
        }
    }

    #[test]
    fn lookups() {
        assert!(is_graph_keyword("GRAPH_TABLE", GraphDialect::PgPgq));
        assert!(is_graph_keyword("Shortest_Path", GraphDialect::SqlServer));
        assert!(!is_graph_keyword("graph_table", GraphDialect::SqlServer));
        assert!(is_graph_keyword("UNWIND", GraphDialect::FalkorDb));
        assert!(!is_graph_keyword(&"x".repeat(100), GraphDialect::PgAge));
        assert!(is_falkordb_command("graph.query"));
        assert!(graph_functions(GraphDialect::PgAge).contains(&"cypher"));
        assert!(graph_functions(GraphDialect::PgAge).contains(&"shortestpath"));
    }
}
