//! Capability probe (spec §5.1, G02, G03): which version and extensions the
//! server has, whether the SQL Server graph catalogs exist, and what that
//! means for the Studio. Detected, never assumed from the product name.
//!
//! [`probe_queries`] only uses functions that exist on every supported
//! version: on SQL Server it asks `COL_LENGTH('sys.tables', 'is_node')`
//! and `OBJECT_ID('sys.edge_constraints')` instead of touching either, so a
//! SQL Server 2016 never sees a graph catalog query (G02).

use super::target::{StudioCapabilities, StudioTarget};
use crate::graph::catalog::{CatalogQuery, CatalogResult, result_by_id};
use sqlly_lang::graph::{GraphDialect, GraphProbe, resolve_graph_profile};
use sqlly_lang::sqlmodel::DatabaseType;

pub const PROBE_ID: &str = "studio.probe";

/// The probe statement(s) for `db` (one result set each).
pub fn probe_queries(db: DatabaseType) -> Vec<CatalogQuery> {
    use DatabaseType::*;
    let text: &str = match db {
        SqlServer | AzureSqlDatabase => {
            "SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)) AS server_version, \
             CAST(SERVERPROPERTY('EngineEdition') AS int) AS engine_edition, \
             CAST(CASE WHEN COL_LENGTH('sys.tables', 'is_node') IS NULL THEN 0 ELSE 1 END AS bit) AS has_graph_tables, \
             CAST(CASE WHEN OBJECT_ID('sys.edge_constraints') IS NULL THEN 0 ELSE 1 END AS bit) AS has_edge_constraints"
        }
        Postgres
        | CockroachDb
        | YugabyteDb
        | AmazonAuroraPostgres
        | AmazonRdsPostgres
        | AzurePostgresFlexible
        | CloudSqlPostgres
        | Neon
        | Supabase
        | WarehousePg => {
            "SELECT current_setting('server_version') AS server_version, \
             (SELECT string_agg(extname, ',') FROM pg_extension) AS extensions"
        }
        Oracle => {
            "SELECT version_full AS server_version FROM product_component_version WHERE ROWNUM = 1"
        }
        DuckDb => {
            "SELECT version() AS server_version, \
             (SELECT string_agg(extension_name, ',') FROM duckdb_extensions() WHERE loaded) AS extensions"
        }
        MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
        | PlanetScale | TiDb => "SELECT VERSION() AS server_version",
        Sqlite | LibSql => "SELECT sqlite_version() AS server_version",
        ClickHouse => "SELECT version() AS server_version",
        Snowflake => "SELECT CURRENT_VERSION() AS server_version",
        Db2 => "SELECT service_level AS server_version FROM sysibmadm.env_inst_info",
        Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => "MODULE LIST",
        Access | Spanner | Teradata | Informix | Databricks | SapHana | Kusto | Lance | LanceDb
        | AnalysisServices | BigQuery | Redshift | MongoDb | DynamoDb | Firestore | CosmosDb
        | Cassandra | Qdrant | Pinecone => {
            return Vec::new();
        }
    };
    vec![CatalogQuery::new(PROBE_ID, text)]
}

fn version_tuple(v: &str) -> Vec<u32> {
    let start = v.find(|c: char| c.is_ascii_digit()).unwrap_or(v.len());
    v[start..]
        .split(|c: char| !c.is_ascii_digit())
        .take(3)
        .map_while(|p| p.parse().ok())
        .collect()
}

fn at_least(v: Option<&str>, want: &[u32]) -> bool {
    v.is_some_and(|v| version_tuple(v).as_slice() >= want)
}

/// Turn the probe result into a target. Missing or unreadable results give
/// the conservative answer (no native graph, no recursion where it is
/// version dependent).
pub fn target_from_probe(db: DatabaseType, results: &[CatalogResult<'_>]) -> StudioTarget {
    use DatabaseType::*;
    let r = result_by_id(results, PROBE_ID);
    let row = r.and_then(|r| r.rows.first());
    let text = |name: &str| r.zip(row).and_then(|(r, row)| r.text(row, name));
    let flag = |name: &str| r.zip(row).is_some_and(|(r, row)| r.flag(row, name));
    let version = text("server_version");
    let mut extensions: Vec<String> = text("extensions")
        .map(|e| e.split(',').map(|s| s.trim().to_string()).collect())
        .unwrap_or_default();
    if matches!(
        db,
        Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb
    ) && let Some(r) = r
    {
        // MODULE LIST: a `name` column per module, or the generic grid
        // of flat `["name", "graph", …]` replies.
        extensions.extend(crate::graph::engines::falkordb::module_names(
            r.columns, r.rows,
        ));
    }
    let ext_refs: Vec<&str> = extensions.iter().map(String::as_str).collect();
    let profile = resolve_graph_profile(
        db,
        &GraphProbe {
            server_version: version.as_deref(),
            extensions: &ext_refs,
        },
    );
    let mut caps = StudioCapabilities::from_profile(db, &profile);
    match db {
        SqlServer | AzureSqlDatabase => {
            // The catalogs decide, not the version number alone.
            if !flag("has_graph_tables") {
                caps.native.retain(|d| *d != GraphDialect::SqlServer);
            }
            let native = caps.native.contains(&GraphDialect::SqlServer);
            caps.sqlserver_edge_constraints = native && flag("has_edge_constraints");
            caps.sqlserver_shortest_path = native && profile.shortest_path;
        }
        Postgres
        | CockroachDb
        | YugabyteDb
        | AmazonAuroraPostgres
        | AmazonRdsPostgres
        | AzurePostgresFlexible
        | CloudSqlPostgres
        | Neon
        | Supabase
        | WarehousePg => {
            // PostgreSQL 19beta3 rejects quantifiers and ANY SHORTEST.
            caps.pgq_quantifiers = false;
            caps.pgq_shortest = false;
        }
        Oracle => {
            // 23ai takes `(…){m,n}` groups; ANY SHORTEST fails (ORA-40987).
            caps.pgq_quantifiers = caps.native.contains(&GraphDialect::OraclePgq);
            caps.pgq_shortest = false;
        }
        DuckDb => {
            // DuckPGQ's quantified groups do not carry per-hop keys; paths use
            // the recursive walk. ANY SHORTEST exists.
            caps.pgq_quantifiers = false;
            // DuckDB 2.0.1 loads duckpgq but does not parse its statements
            // (CREATE PROPERTY GRAPH / GRAPH_TABLE are syntax errors there;
            // 1.3 and 1.4 work), so a loaded extension is not enough.
            if at_least(version.as_deref(), &[2]) {
                caps.native.retain(|d| *d != GraphDialect::DuckPgq);
                caps.pgq_shortest = false;
            }
        }
        MySql | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql | PlanetScale => {
            let maria = version
                .as_deref()
                .is_some_and(|v| v.to_ascii_lowercase().contains("mariadb"));
            caps.recursive_cte = if maria {
                at_least(version.as_deref(), &[10, 2, 2])
            } else {
                at_least(version.as_deref(), &[8])
            };
        }
        MariaDb => caps.recursive_cte = at_least(version.as_deref(), &[10, 2, 2]),
        Sqlite | LibSql => caps.recursive_cte = at_least(version.as_deref(), &[3, 8, 3]),
        // ClickHouse's recursive CTEs are not used by the Studio.
        ClickHouse => caps.recursive_cte = false,
        _ => {}
    }
    StudioTarget {
        db,
        server_version: version,
        caps,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::event::{CellValue, ResultColumn};

    fn probe(db: DatabaseType, cols: &[&str], row: Vec<CellValue>) -> StudioTarget {
        let columns: Vec<ResultColumn> = cols
            .iter()
            .map(|n| ResultColumn {
                name: n.to_string(),
                data_type: String::new(),
                nullable: true,
            })
            .collect();
        let rows = vec![row];
        target_from_probe(
            db,
            &[CatalogResult {
                id: PROBE_ID,
                columns: &columns,
                rows: &rows,
            }],
        )
    }

    fn tsql(version: &str, graph: bool, ec: bool) -> StudioTarget {
        probe(
            DatabaseType::SqlServer,
            &[
                "server_version",
                "engine_edition",
                "has_graph_tables",
                "has_edge_constraints",
            ],
            vec![
                CellValue::String(version.into()),
                CellValue::I64(3),
                CellValue::Bool(graph),
                CellValue::Bool(ec),
            ],
        )
    }

    #[test]
    fn sqlserver_probe_never_touches_graph_catalogs() {
        let q = probe_queries(DatabaseType::SqlServer);
        let text = &q[0].text;
        assert!(text.contains("COL_LENGTH('sys.tables', 'is_node')"));
        assert!(!text.contains("FROM sys.tables"));
        assert!(!text.contains("FROM sys.edge_constraints"));
    }

    #[test]
    fn lance_datasets_do_not_emit_graph_probes() {
        for database_type in [DatabaseType::Lance, DatabaseType::LanceDb] {
            assert!(probe_queries(database_type).is_empty());
        }
    }

    #[test]
    fn sqlserver_2016_2017_2019() {
        let t16 = tsql("13.0.5026.0", false, false);
        assert!(t16.caps.native.is_empty());
        assert!(!t16.caps.sqlserver_shortest_path);
        assert!(t16.caps.recursive_cte);
        let t17 = tsql("14.0.1000.169", true, false);
        assert_eq!(t17.caps.native, vec![GraphDialect::SqlServer]);
        assert!(!t17.caps.sqlserver_shortest_path && !t17.caps.sqlserver_edge_constraints);
        let t19 = tsql("15.0.2000.5", true, true);
        assert!(t19.caps.sqlserver_shortest_path && t19.caps.sqlserver_edge_constraints);
    }

    #[test]
    fn postgres_19_has_pgq_without_quantifiers() {
        let t = probe(
            DatabaseType::Postgres,
            &["server_version", "extensions"],
            vec![
                CellValue::String("19beta3".into()),
                CellValue::String("plpgsql,age".into()),
            ],
        );
        assert_eq!(
            t.caps.native,
            vec![GraphDialect::PgPgq, GraphDialect::PgAge]
        );
        assert!(!t.caps.pgq_quantifiers && !t.caps.pgq_shortest);
    }

    #[test]
    fn oracle_mysql_sqlite_falkor() {
        let o = probe(
            DatabaseType::Oracle,
            &["server_version"],
            vec![CellValue::String("23.26.4.0.0".into())],
        );
        assert!(o.caps.pgq_quantifiers && !o.caps.pgq_shortest);
        let m = probe(
            DatabaseType::MySql,
            &["server_version"],
            vec![CellValue::String("5.7.44".into())],
        );
        assert!(!m.caps.recursive_cte);
        let m8 = probe(
            DatabaseType::MySql,
            &["server_version"],
            vec![CellValue::String("8.4.3".into())],
        );
        assert!(m8.caps.recursive_cte);
        let maria = probe(
            DatabaseType::MySql,
            &["server_version"],
            vec![CellValue::String("10.11.6-MariaDB".into())],
        );
        assert!(maria.caps.recursive_cte);
        let duck = |v: &str| {
            probe(
                DatabaseType::DuckDb,
                &["server_version", "extensions"],
                vec![
                    CellValue::String(v.into()),
                    CellValue::String("duckpgq".into()),
                ],
            )
        };
        assert_eq!(duck("v1.4.1").caps.native, vec![GraphDialect::DuckPgq]);
        assert!(duck("v2.0.1").caps.native.is_empty());
        let f = probe(
            DatabaseType::Redis,
            &["name"],
            vec![CellValue::String("graph".into())],
        );
        assert_eq!(f.caps.native, vec![GraphDialect::FalkorDb]);
        // The generic (index, value) grid: the index is not a module name.
        let generic = probe(
            DatabaseType::Redis,
            &["index", "value"],
            vec![
                CellValue::I64(0),
                CellValue::String(r#"["name","graph","ver",60201]"#.into()),
            ],
        );
        assert_eq!(generic.caps.native, vec![GraphDialect::FalkorDb]);
    }
}
