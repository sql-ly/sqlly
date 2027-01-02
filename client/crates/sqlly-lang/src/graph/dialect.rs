//! Which graph dialects an engine speaks, and which of the graph features
//! (numbered 1–20 in `docs/graph/ownership.md`) each dialect supports.
//!
//! Resolution is pure: callers pass the engine type, the server version they
//! already probed, and the extensions/modules they found installed, and get
//! back a [`GraphEngineProfile`]. Nothing here talks to a server.

use crate::sqlmodel::{DatabaseType, Dialect};
use serde::{Deserialize, Serialize};

/// A graph query dialect. One engine can speak several (PostgreSQL 19 with
/// the Apache AGE extension speaks both [`GraphDialect::PgPgq`] and
/// [`GraphDialect::PgAge`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum GraphDialect {
    /// PostgreSQL 19+ SQL/PGQ: `CREATE PROPERTY GRAPH`, `GRAPH_TABLE`.
    PgPgq,
    /// Apache AGE on PostgreSQL: openCypher inside `cypher('g', $$ … $$)`.
    PgAge,
    /// SQL Server 2017+ graph tables (`AS NODE` / `AS EDGE`, `MATCH`),
    /// `SHORTEST_PATH` from 2019.
    SqlServer,
    /// Oracle Database 23ai SQL/PGQ.
    OraclePgq,
    /// DuckDB with the `duckpgq` community extension.
    DuckPgq,
    /// FalkorDB / RedisGraph module on Redis: `GRAPH.QUERY g "<cypher>"`.
    FalkorDb,
}

/// The surface syntax a dialect writes path patterns in. The three front-ends
/// in [`crate::graph::pattern`] all produce the same AST.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PatternSyntax {
    /// ISO SQL/PGQ: `(a IS Person)-[e IS Knows]->(b)`.
    SqlPgq,
    /// SQL Server: `MATCH(a-(e)->b)`, labels come from the FROM clause.
    SqlServerMatch,
    /// openCypher: `(a:Person)-[:KNOWS]->(b)`.
    Cypher,
}

impl GraphDialect {
    pub const ALL: [GraphDialect; 6] = [
        GraphDialect::PgPgq,
        GraphDialect::PgAge,
        GraphDialect::SqlServer,
        GraphDialect::OraclePgq,
        GraphDialect::DuckPgq,
        GraphDialect::FalkorDb,
    ];

    /// Stable identifier for settings, logs and test names.
    pub fn id(self) -> &'static str {
        match self {
            GraphDialect::PgPgq => "pg-pgq",
            GraphDialect::PgAge => "pg-age",
            GraphDialect::SqlServer => "sqlserver",
            GraphDialect::OraclePgq => "oracle-pgq",
            GraphDialect::DuckPgq => "duckpgq",
            GraphDialect::FalkorDb => "falkordb",
        }
    }

    /// Human name (not translated: these are product names).
    pub fn display_name(self) -> &'static str {
        match self {
            GraphDialect::PgPgq => "PostgreSQL SQL/PGQ",
            GraphDialect::PgAge => "Apache AGE",
            GraphDialect::SqlServer => "SQL Server graph",
            GraphDialect::OraclePgq => "Oracle SQL/PGQ",
            GraphDialect::DuckPgq => "DuckDB DuckPGQ",
            GraphDialect::FalkorDb => "FalkorDB",
        }
    }

    /// Short tag for tight spots such as a schema-tree row, where the full
    /// name would crowd out the graph's own name (not translated either).
    pub fn short_name(self) -> &'static str {
        match self {
            GraphDialect::PgPgq | GraphDialect::OraclePgq => "SQL/PGQ",
            GraphDialect::PgAge => "AGE",
            GraphDialect::SqlServer => "MATCH",
            GraphDialect::DuckPgq => "DuckPGQ",
            GraphDialect::FalkorDb => "FalkorDB",
        }
    }

    pub fn pattern_syntax(self) -> PatternSyntax {
        match self {
            GraphDialect::PgPgq | GraphDialect::OraclePgq | GraphDialect::DuckPgq => {
                PatternSyntax::SqlPgq
            }
            GraphDialect::SqlServer => PatternSyntax::SqlServerMatch,
            GraphDialect::PgAge | GraphDialect::FalkorDb => PatternSyntax::Cypher,
        }
    }

    /// The relational SQL family the surrounding statement is written in.
    /// `None` for FalkorDB, whose queries are Redis commands.
    pub fn sql_dialect(self) -> Option<Dialect> {
        match self {
            GraphDialect::PgPgq | GraphDialect::PgAge | GraphDialect::DuckPgq => {
                Some(Dialect::Postgres)
            }
            GraphDialect::SqlServer => Some(Dialect::SqlServer),
            GraphDialect::OraclePgq => Some(Dialect::Oracle),
            GraphDialect::FalkorDb => None,
        }
    }

    /// True when graphs are declared over ordinary tables (SQL/PGQ), so
    /// vertex/edge tables can be any table or view.
    pub fn is_sql_pgq(self) -> bool {
        self.pattern_syntax() == PatternSyntax::SqlPgq
    }

    /// Features this dialect supports. See [`GraphFeature`].
    pub fn features(self) -> GraphFeatureSet {
        use GraphFeature::*;
        let all_native = GraphFeatureSet::from_slice(&[
            Grammar,
            PatternIntelliSense,
            PropertyCompletion,
            PatternLint,
            Snippets,
            SchemaTree,
            Designer,
            SchemaDiagram,
            ResultGraphView,
            ExpandOnDoubleClick,
            PathView,
            StyleByLabel,
            LinkedSelection,
            CrossEngine,
            PlanAnnotations,
            IndexAdvisor,
            StatsPanel,
        ]);
        match self {
            GraphDialect::PgPgq | GraphDialect::OraclePgq | GraphDialect::DuckPgq => all_native
                .with(GenerateFromForeignKeys)
                .with(CypherConversion)
                .with(CteRewrite),
            GraphDialect::SqlServer => all_native
                .with(GenerateFromForeignKeys)
                .with(CypherConversion)
                .with(CteRewrite),
            // AGE: Cypher in, so conversion targets `cypher()` calls; no FK
            // mapping because AGE stores its own label tables.
            GraphDialect::PgAge => all_native.with(CypherConversion),
            // FalkorDB already speaks Cypher and has no foreign keys or CTEs.
            GraphDialect::FalkorDb => all_native,
        }
    }

    pub fn supports(self, feature: GraphFeature) -> bool {
        self.features().contains(feature)
    }
}

/// The twenty graph features. The discriminant is the feature number used in
/// `docs/graph/ownership.md` and the per-slice module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[repr(u8)]
pub enum GraphFeature {
    Grammar = 1,
    PatternIntelliSense = 2,
    PropertyCompletion = 3,
    PatternLint = 4,
    Snippets = 5,
    SchemaTree = 6,
    GenerateFromForeignKeys = 7,
    Designer = 8,
    SchemaDiagram = 9,
    ResultGraphView = 10,
    ExpandOnDoubleClick = 11,
    PathView = 12,
    StyleByLabel = 13,
    LinkedSelection = 14,
    CypherConversion = 15,
    CteRewrite = 16,
    CrossEngine = 17,
    PlanAnnotations = 18,
    IndexAdvisor = 19,
    StatsPanel = 20,
}

impl GraphFeature {
    pub const ALL: [GraphFeature; 20] = [
        GraphFeature::Grammar,
        GraphFeature::PatternIntelliSense,
        GraphFeature::PropertyCompletion,
        GraphFeature::PatternLint,
        GraphFeature::Snippets,
        GraphFeature::SchemaTree,
        GraphFeature::GenerateFromForeignKeys,
        GraphFeature::Designer,
        GraphFeature::SchemaDiagram,
        GraphFeature::ResultGraphView,
        GraphFeature::ExpandOnDoubleClick,
        GraphFeature::PathView,
        GraphFeature::StyleByLabel,
        GraphFeature::LinkedSelection,
        GraphFeature::CypherConversion,
        GraphFeature::CteRewrite,
        GraphFeature::CrossEngine,
        GraphFeature::PlanAnnotations,
        GraphFeature::IndexAdvisor,
        GraphFeature::StatsPanel,
    ];

    pub fn number(self) -> u8 {
        self as u8
    }

    pub fn from_number(n: u8) -> Option<GraphFeature> {
        GraphFeature::ALL
            .get(usize::from(n).checked_sub(1)?)
            .copied()
    }
}

/// A small bitset of [`GraphFeature`]s.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GraphFeatureSet(u32);

impl GraphFeatureSet {
    pub const EMPTY: GraphFeatureSet = GraphFeatureSet(0);

    pub fn from_slice(features: &[GraphFeature]) -> Self {
        features.iter().fold(Self::EMPTY, |s, f| s.with(*f))
    }

    #[must_use]
    pub fn with(self, f: GraphFeature) -> Self {
        GraphFeatureSet(self.0 | (1 << f.number()))
    }

    #[must_use]
    pub fn union(self, other: GraphFeatureSet) -> Self {
        GraphFeatureSet(self.0 | other.0)
    }

    pub fn contains(self, f: GraphFeature) -> bool {
        self.0 & (1 << f.number()) != 0
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn iter(self) -> impl Iterator<Item = GraphFeature> {
        GraphFeature::ALL
            .into_iter()
            .filter(move |f| self.contains(*f))
    }
}

/// Features available through the recursive-CTE fallback on engines with no
/// graph support of their own (feature 16): MySQL, SQLite, libSQL,
/// ClickHouse, and PostgreSQL/SQL Server/Oracle/DuckDB servers too old for
/// their native graph syntax.
pub fn cte_fallback_features() -> GraphFeatureSet {
    use GraphFeature::*;
    GraphFeatureSet::from_slice(&[
        Snippets,
        ResultGraphView,
        PathView,
        StyleByLabel,
        LinkedSelection,
        CteRewrite,
        CrossEngine,
        IndexAdvisor,
    ])
}

/// What one connected server can do with graphs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphEngineProfile {
    /// Native graph dialects, most preferred first.
    pub dialects: Vec<GraphDialect>,
    /// The engine can run recursive CTEs, so pattern queries can be lowered
    /// to them (feature 16) even without native graph syntax.
    pub cte_fallback: bool,
    /// SQL Server 2019+: `SHORTEST_PATH` / `LAST_NODE` are available.
    pub shortest_path: bool,
}

impl GraphEngineProfile {
    pub fn primary(&self) -> Option<GraphDialect> {
        self.dialects.first().copied()
    }

    pub fn has_native_graph(&self) -> bool {
        !self.dialects.is_empty()
    }

    /// Union of every native dialect's features plus the CTE fallback set.
    pub fn features(&self) -> GraphFeatureSet {
        let native = self
            .dialects
            .iter()
            .fold(GraphFeatureSet::EMPTY, |s, d| s.union(d.features()));
        if self.cte_fallback {
            native.union(cte_fallback_features())
        } else {
            native
        }
    }

    pub fn supports(&self, feature: GraphFeature) -> bool {
        self.features().contains(feature)
    }
}

/// What the caller already knows about the server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GraphProbe<'a> {
    /// Server version string as reported (`"19.1"`, `"16.0.4135.4"`,
    /// `"23.4.0.24.05"`, `"PostgreSQL 19beta1 on …"`). Leading text is skipped.
    pub server_version: Option<&'a str>,
    /// Installed extensions (PostgreSQL `pg_extension.extname`, DuckDB
    /// loaded extensions) or Redis modules (`MODULE LIST` names), any case.
    pub extensions: &'a [&'a str],
}

/// Resolve which graph dialects a server speaks.
pub fn resolve_graph_profile(db: DatabaseType, probe: &GraphProbe<'_>) -> GraphEngineProfile {
    use DatabaseType::*;
    let major = probe.server_version.and_then(parse_major_version);
    let has_ext = |name: &str| {
        probe
            .extensions
            .iter()
            .any(|e| e.eq_ignore_ascii_case(name))
    };
    let mut profile = GraphEngineProfile::default();
    match db {
        Postgres
        | AmazonAuroraPostgres
        | AmazonRdsPostgres
        | AzurePostgresFlexible
        | CloudSqlPostgres
        | Neon
        | Supabase => {
            if major.is_some_and(|m| m >= 19) {
                profile.dialects.push(GraphDialect::PgPgq);
            }
            if has_ext("age") {
                profile.dialects.push(GraphDialect::PgAge);
            }
            profile.cte_fallback = true;
        }
        SqlServer | AzureSqlDatabase => {
            // Azure SQL Database always has graph; its reported major is 12.
            if db == AzureSqlDatabase || major.is_some_and(|m| m >= 14) {
                profile.dialects.push(GraphDialect::SqlServer);
            }
            profile.shortest_path = db == AzureSqlDatabase || major.is_some_and(|m| m >= 15);
            profile.cte_fallback = true;
        }
        Oracle => {
            if major.is_some_and(|m| m >= 23) {
                profile.dialects.push(GraphDialect::OraclePgq);
            }
            profile.cte_fallback = true;
        }
        DuckDb => {
            if has_ext("duckpgq") {
                profile.dialects.push(GraphDialect::DuckPgq);
            }
            profile.cte_fallback = true;
        }
        Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => {
            if has_ext("graph") || has_ext("falkordb") || has_ext("redisgraph") {
                profile.dialects.push(GraphDialect::FalkorDb);
            }
        }
        MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
        | PlanetScale | TiDb | Sqlite | LibSql | ClickHouse | CockroachDb | YugabyteDb
        | WarehousePg => {
            profile.cte_fallback = true;
        }
        Db2 | Access | Snowflake | Spanner | Teradata | Informix | Databricks | SapHana | Kusto
        | Lance | LanceDb | BigQuery | Redshift | AnalysisServices | MongoDb | DynamoDb
        | Firestore | CosmosDb | Cassandra | Qdrant | Pinecone => {}
    }
    profile
}

/// First run of digits in the version string, as the major version.
/// `"PostgreSQL 19beta1"` → 19, `"16.0.4135.4"` → 16.
pub fn parse_major_version(version: &str) -> Option<u32> {
    let start = version.find(|c: char| c.is_ascii_digit())?;
    let digits: String = version[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .take(6)
        .collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_numbers_round_trip() {
        for (i, f) in GraphFeature::ALL.iter().enumerate() {
            assert_eq!(f.number() as usize, i + 1);
            assert_eq!(GraphFeature::from_number(f.number()), Some(*f));
        }
        assert_eq!(GraphFeature::from_number(0), None);
        assert_eq!(GraphFeature::from_number(21), None);
    }

    #[test]
    fn version_parsing() {
        assert_eq!(parse_major_version("19.1"), Some(19));
        assert_eq!(parse_major_version("PostgreSQL 19beta1 on x86"), Some(19));
        assert_eq!(parse_major_version("16.0.4135.4"), Some(16));
        assert_eq!(parse_major_version("none"), None);
        assert_eq!(parse_major_version(""), None);
    }

    #[test]
    fn postgres_versions_and_age() {
        let p = resolve_graph_profile(
            DatabaseType::Postgres,
            &GraphProbe {
                server_version: Some("18.2"),
                extensions: &[],
            },
        );
        assert!(!p.has_native_graph());
        assert!(p.cte_fallback);
        assert!(p.supports(GraphFeature::CteRewrite));
        assert!(!p.supports(GraphFeature::Grammar));

        let p = resolve_graph_profile(
            DatabaseType::Postgres,
            &GraphProbe {
                server_version: Some("19.0"),
                extensions: &["AGE"],
            },
        );
        assert_eq!(p.dialects, vec![GraphDialect::PgPgq, GraphDialect::PgAge]);
        assert!(p.supports(GraphFeature::StatsPanel));
    }

    #[test]
    fn sqlserver_shortest_path_from_2019() {
        let p17 = resolve_graph_profile(
            DatabaseType::SqlServer,
            &GraphProbe {
                server_version: Some("14.0.1000"),
                extensions: &[],
            },
        );
        assert_eq!(p17.primary(), Some(GraphDialect::SqlServer));
        assert!(!p17.shortest_path);
        let p19 = resolve_graph_profile(
            DatabaseType::SqlServer,
            &GraphProbe {
                server_version: Some("15.0.2000"),
                extensions: &[],
            },
        );
        assert!(p19.shortest_path);
        let p16 = resolve_graph_profile(
            DatabaseType::SqlServer,
            &GraphProbe {
                server_version: Some("13.0"),
                extensions: &[],
            },
        );
        assert!(!p16.has_native_graph());
    }

    #[test]
    fn fallback_only_engines() {
        for db in [
            DatabaseType::MySql,
            DatabaseType::Sqlite,
            DatabaseType::LibSql,
            DatabaseType::ClickHouse,
        ] {
            let p = resolve_graph_profile(db, &GraphProbe::default());
            assert!(!p.has_native_graph(), "{db:?}");
            assert!(p.cte_fallback, "{db:?}");
        }
    }

    #[test]
    fn redis_needs_graph_module() {
        let none = resolve_graph_profile(DatabaseType::Redis, &GraphProbe::default());
        assert!(!none.has_native_graph() && !none.cte_fallback);
        let falkor = resolve_graph_profile(
            DatabaseType::Redis,
            &GraphProbe {
                server_version: None,
                extensions: &["graph"],
            },
        );
        assert_eq!(falkor.primary(), Some(GraphDialect::FalkorDb));
        assert!(!falkor.supports(GraphFeature::CteRewrite));
    }

    #[test]
    fn lance_has_no_graph_or_recursive_cte_fallback() {
        for db in [DatabaseType::Lance, DatabaseType::LanceDb] {
            let profile = resolve_graph_profile(
                db,
                &GraphProbe {
                    server_version: Some("19.0"),
                    extensions: &["age", "duckpgq"],
                },
            );
            assert!(!profile.has_native_graph(), "{db:?}");
            assert!(!profile.cte_fallback, "{db:?}");
            assert!(profile.features().is_empty(), "{db:?}");
        }
    }

    #[test]
    fn every_native_dialect_has_core_features() {
        for d in GraphDialect::ALL {
            for f in [
                GraphFeature::Grammar,
                GraphFeature::PatternIntelliSense,
                GraphFeature::ResultGraphView,
                GraphFeature::CrossEngine,
            ] {
                assert!(d.supports(f), "{d:?} lacks {f:?}");
            }
        }
        assert!(!GraphDialect::FalkorDb.supports(GraphFeature::CypherConversion));
        assert!(GraphDialect::PgAge.supports(GraphFeature::CypherConversion));
    }
}
