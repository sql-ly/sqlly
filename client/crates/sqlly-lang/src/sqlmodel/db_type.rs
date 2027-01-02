//! Database engine identity and capability metadata.
//!
//! `Dialect` (lib.rs) is the *parser family* axis — the five grammars the
//! tokenizer/parser understand. `DatabaseType` is the *engine* axis: the
//! concrete product a connection talks to. Engines map onto the five
//! families, and each engine carries its own capability profile: which
//! operations, keywords, and features it supports, how it quotes identifiers,
//! how it limits row counts, and how logical types map onto native storage.
//!
//! Everything here is pure data (serde-serializable, no I/O) so the whole
//! profile can be reported down-stack as part of the data model and later
//! consumed by the UI to enable/disable/rewrite actions per connection.
//! The flagship pattern equivalency is row limiting: "view top 1000" renders
//! `SELECT TOP 1000 …` on SQL Server, `… LIMIT 1000` on SQLite/MySQL,
//! `… FETCH FIRST 1000 ROWS ONLY` on Oracle/Db2, and `SELECT FIRST 1000 …`
//! on Informix — same intent, per-engine SQL.

use crate::sqlmodel::Dialect;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// DatabaseType
// ---------------------------------------------------------------------------

/// The concrete database engine behind a connection. The reference set the
/// product aims to understand; adding an engine means filling in one row of
/// each capability matrix below.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
pub enum DatabaseType {
    #[default]
    SqlServer,
    AzureSqlDatabase,
    Postgres,
    MySql,
    MariaDb,
    Sqlite,
    /// libSQL: SQLite's dialect served over the network by `sqld` or Turso
    /// Cloud (Hrana over HTTP).
    LibSql,
    Oracle,
    Db2,
    Access,
    /// Amazon Aurora. Ships MySQL- and PostgreSQL-compatible editions; we
    /// default to the MySQL wire profile — use `Postgres` for the pg edition.
    AmazonAurora,
    /// Amazon RDS is an engine host, not an engine; profiled here as its
    /// MySQL-compatible default. Connections should prefer the concrete
    /// engine variant when it is known.
    AmazonRds,
    Snowflake,
    CockroachDb,
    /// Google Cloud Spanner (GoogleSQL interface).
    Spanner,
    YugabyteDb,
    /// Amazon Aurora PostgreSQL-compatible edition (PostgreSQL wire).
    AmazonAuroraPostgres,
    /// Amazon RDS for PostgreSQL (PostgreSQL wire).
    AmazonRdsPostgres,
    /// Azure Database for PostgreSQL flexible server (PostgreSQL wire, TLS required).
    AzurePostgresFlexible,
    /// Azure Database for MySQL flexible server (MySQL wire, TLS required).
    AzureMySqlFlexible,
    /// Google Cloud SQL for PostgreSQL.
    CloudSqlPostgres,
    /// Google Cloud SQL for MySQL.
    CloudSqlMySql,
    /// Neon serverless PostgreSQL (TLS required).
    Neon,
    /// Supabase-hosted PostgreSQL.
    Supabase,
    /// PlanetScale (Vitess) MySQL-compatible (TLS required).
    PlanetScale,
    /// TiDB, MySQL-compatible distributed SQL (port 4000, no stored procedures).
    TiDb,
    Teradata,
    DuckDb,
    Informix,
    /// Databricks SQL (Spark SQL surface).
    Databricks,
    SapHana,
    /// ClickHouse, spoken over its HTTP interface.
    ClickHouse,
    /// Redis, the key-value store, spoken over RESP. Not SQL: the editor
    /// runs one command per line and the explorer is a key browser.
    Redis,
    /// Valkey, the Linux Foundation fork of Redis (RESP, Redis-compatible).
    Valkey,
    /// KeyDB, a multithreaded Redis fork (RESP, Redis-compatible).
    KeyDb,
    /// DragonflyDB, a Redis-compatible in-memory store (RESP).
    DragonflyDb,
    /// Amazon ElastiCache for Redis / Valkey (RESP, TLS by default).
    AmazonElastiCache,
    /// Amazon MemoryDB (RESP, TLS required).
    AmazonMemoryDb,
    /// EDB WarehousePG, the open-source Greenplum fork: PostgreSQL wire and
    /// catalog, with tables spread across segments by a distribution key.
    WarehousePg,
    /// One raw Lance dataset directory (a `.lance` path), queried through
    /// DataFusion. Not a PostgreSQL wire-compatible engine.
    Lance,
    /// An embedded LanceDB directory containing Lance datasets, queried
    /// through DataFusion. Not a PostgreSQL wire-compatible engine.
    LanceDb,
    /// Azure Data Explorer (Kusto) and Microsoft Fabric KQL databases,
    /// spoken over the Kusto REST API. Not SQL: queries are KQL and
    /// management commands start with a dot.
    Kusto,
    /// Google BigQuery (GoogleSQL over the BigQuery REST API).
    BigQuery,
    /// Amazon Redshift, provisioned or Serverless: a PostgreSQL 8.0
    /// descendant reached over the PostgreSQL protocol, with its own catalog
    /// and no PostgreSQL tooling, so it is not a `PostgresWire` engine.
    Redshift,
    /// Power BI / Fabric semantic models and SQL Server Analysis Services
    /// published over HTTP. Not SQL: queries are DAX (or MDX and `$SYSTEM`
    /// metadata queries on Analysis Services), and always read-only.
    AnalysisServices,
    /// MongoDB and the servers that speak its wire protocol. Not SQL: a query
    /// tab holds shell method calls (see [`crate::docstore`]).
    MongoDb,
    /// Amazon DynamoDB, and DynamoDB Local.
    DynamoDb,
    /// Google Cloud Firestore, and its emulator.
    Firestore,
    /// Azure Cosmos DB for NoSQL, and its emulator.
    CosmosDb,
    /// Apache Cassandra and ScyllaDB (CQL).
    Cassandra,
    /// The Qdrant vector database.
    Qdrant,
    /// The Pinecone vector database.
    Pinecone,
}

impl DatabaseType {
    pub const ALL: [DatabaseType; 52] = [
        DatabaseType::SqlServer,
        DatabaseType::AzureSqlDatabase,
        DatabaseType::Postgres,
        DatabaseType::MySql,
        DatabaseType::MariaDb,
        DatabaseType::Sqlite,
        DatabaseType::LibSql,
        DatabaseType::Oracle,
        DatabaseType::Db2,
        DatabaseType::Access,
        DatabaseType::AmazonAurora,
        DatabaseType::AmazonRds,
        DatabaseType::Snowflake,
        DatabaseType::CockroachDb,
        DatabaseType::Spanner,
        DatabaseType::YugabyteDb,
        DatabaseType::AmazonAuroraPostgres,
        DatabaseType::AmazonRdsPostgres,
        DatabaseType::AzurePostgresFlexible,
        DatabaseType::AzureMySqlFlexible,
        DatabaseType::CloudSqlPostgres,
        DatabaseType::CloudSqlMySql,
        DatabaseType::Neon,
        DatabaseType::Supabase,
        DatabaseType::PlanetScale,
        DatabaseType::TiDb,
        DatabaseType::Teradata,
        DatabaseType::DuckDb,
        DatabaseType::Informix,
        DatabaseType::Databricks,
        DatabaseType::SapHana,
        DatabaseType::ClickHouse,
        DatabaseType::Redis,
        DatabaseType::Valkey,
        DatabaseType::KeyDb,
        DatabaseType::DragonflyDb,
        DatabaseType::AmazonElastiCache,
        DatabaseType::AmazonMemoryDb,
        DatabaseType::WarehousePg,
        DatabaseType::Lance,
        DatabaseType::LanceDb,
        DatabaseType::Kusto,
        DatabaseType::BigQuery,
        DatabaseType::Redshift,
        DatabaseType::AnalysisServices,
        DatabaseType::MongoDb,
        DatabaseType::DynamoDb,
        DatabaseType::Firestore,
        DatabaseType::CosmosDb,
        DatabaseType::Cassandra,
        DatabaseType::Qdrant,
        DatabaseType::Pinecone,
    ];

    pub fn display_name(self) -> &'static str {
        use DatabaseType::*;
        match self {
            SqlServer => "Microsoft SQL Server",
            AzureSqlDatabase => "Azure SQL Database",
            Postgres => "PostgreSQL",
            MySql => "MySQL",
            MariaDb => "MariaDB",
            Sqlite => "SQLite",
            LibSql => "libSQL / Turso",
            Oracle => "Oracle Database",
            Db2 => "IBM Db2",
            Access => "Microsoft Access",
            AmazonAurora => "Amazon Aurora MySQL",
            AmazonRds => "Amazon RDS for MySQL",
            Snowflake => "Snowflake",
            CockroachDb => "CockroachDB",
            Spanner => "Google Cloud Spanner",
            YugabyteDb => "YugabyteDB",
            AmazonAuroraPostgres => "Amazon Aurora PostgreSQL",
            AmazonRdsPostgres => "Amazon RDS for PostgreSQL",
            AzurePostgresFlexible => "Azure Database for PostgreSQL",
            AzureMySqlFlexible => "Azure Database for MySQL",
            CloudSqlPostgres => "Google Cloud SQL for PostgreSQL",
            CloudSqlMySql => "Google Cloud SQL for MySQL",
            Neon => "Neon",
            Supabase => "Supabase",
            WarehousePg => "WarehousePG",
            PlanetScale => "PlanetScale",
            TiDb => "TiDB",
            Teradata => "Teradata",
            DuckDb => "DuckDB",
            Informix => "IBM Informix",
            Databricks => "Databricks SQL",
            SapHana => "SAP HANA",
            ClickHouse => "ClickHouse",
            Redis => "Redis",
            Valkey => "Valkey",
            KeyDb => "KeyDB",
            DragonflyDb => "DragonflyDB",
            AmazonElastiCache => "Amazon ElastiCache",
            AmazonMemoryDb => "Amazon MemoryDB",
            Lance => "Lance",
            LanceDb => "LanceDB",
            Kusto => "Azure Data Explorer (Kusto)",
            AnalysisServices => "Analysis Services / Power BI",
            BigQuery => "Google BigQuery",
            Redshift => "Amazon Redshift",
            MongoDb => "MongoDB",
            DynamoDb => "Amazon DynamoDB",
            Firestore => "Google Cloud Firestore",
            CosmosDb => "Azure Cosmos DB",
            Cassandra => "Apache Cassandra",
            Qdrant => "Qdrant",
            Pinecone => "Pinecone",
        }
    }

    /// Whether this is a local Lance dataset or an embedded LanceDB directory.
    pub fn is_lance(self) -> bool {
        matches!(self, DatabaseType::Lance | DatabaseType::LanceDb)
    }

    /// Nearest parser family. Engines the parser has no dedicated grammar for
    /// borrow the closest one; capability lookups below never go through the
    /// family, so a borrowed grammar does not leak wrong capabilities.
    pub fn family(self) -> Dialect {
        use DatabaseType::*;
        match self {
            SqlServer | AzureSqlDatabase | Access => Dialect::SqlServer,
            Postgres
            | CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg
            | DuckDb
            | Snowflake
            | Spanner
            | Databricks
            | Redshift
            // Only the editor grammar is borrowed. Lance executes DataFusion
            // SQL, not PostgreSQL, and has its own capabilities below.
            | Lance
            | LanceDb => Dialect::Postgres,
            // ClickHouse borrows the MySQL grammar: backtick identifiers, the
            // database is the namespace level (no catalog above it), and
            // LIMIT/OFFSET row limiting. Its identifiers are case-sensitive,
            // which no family models exactly; MySQL's case-insensitive fold is
            // the forgiving choice for completion lookups.
            MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
            | PlanetScale | TiDb | ClickHouse => Dialect::MySql,
            // MySQL is the only family that reads GoogleSQL's backtick
            // identifiers, `"…"` strings and `#` comments. BigQuery's extra
            // namespace level (project.dataset.table) is declared in
            // `supports_feature`, since the MySQL family has no catalogs.
            BigQuery => Dialect::MySql,
            Oracle | Db2 | Teradata | Informix | SapHana => Dialect::Oracle,
            // libSQL is SQLite's own grammar served over the network.
            Sqlite | LibSql => Dialect::Sqlite,
            // Redis is not SQL. Command-engine tabs highlight their words
            // from the command's own syntax, so this dialect is only the
            // fallback for code that still asks a command engine for a SQL
            // grammar; MySQL is harmless there because it shares Redis's
            // `#` line comments and double-quoted strings.
            Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => {
                Dialect::MySql
            }
            // Kusto is not SQL either: KQL tabs go through `sqlly_lang::kql`.
            // SQL Server is the least-wrong fallback for code that still asks
            // for a SQL grammar, because Kusto's own SQL surface is T-SQL.
            Kusto => Dialect::SqlServer,
            // DAX tabs go through `sqlly_lang::dax`; the fallback shares
            // `[bracketed]` names, `--` and `/* */` comments with DAX.
            AnalysisServices => Dialect::SqlServer,
            // Document stores have their own languages (`crate::docstore`).
            // The same harmless fallback as Redis, for the same reason.
            MongoDb | DynamoDb | Firestore | CosmosDb | Cassandra | Qdrant | Pinecone => {
                Dialect::MySql
            }
        }
    }

    /// Whether the two dashes in front of `next` start a line comment.
    ///
    /// To MySQL and the servers that share its lexer they do only before a
    /// space, a control character or the end of the text: `5--1` is a sum
    /// and `--DELETE …` an error. The engines are listed one by one, because
    /// others borrow the MySQL family (ClickHouse, BigQuery) and read every
    /// `--` as a comment. Cutting a script by the wrong rule runs what its
    /// author commented out.
    pub fn dashes_open_comment(self, next: Option<char>) -> bool {
        use DatabaseType::*;
        let needs_space = matches!(
            self,
            MySql
                | MariaDb
                | AmazonAurora
                | AmazonRds
                | AzureMySqlFlexible
                | CloudSqlMySql
                | PlanetScale
                | TiDb
        );
        !needs_space || next.is_none_or(|c| c <= ' ' || c == '\x7f')
    }

    /// True for engines whose "queries" are not SQL at all (Redis and its
    /// protocol relatives): no parser, IntelliSense, validation, formatting,
    /// or statement splitting applies; the editor runs one command per line.
    pub fn is_command_engine(self) -> bool {
        self.connection_kind() == ConnectionKind::Resp
    }

    /// True for engines queried in KQL (Azure Data Explorer / Fabric KQL
    /// databases): the SQL parser, splitter, formatter and SQL IntelliSense
    /// do not apply, and text whose first token is `.` is a management
    /// command rather than a query.
    pub fn is_kql(self) -> bool {
        self.connection_kind() == ConnectionKind::KustoHttp
    }

    /// True for document, wide-column and vector stores, reached through the
    /// `sqlly-docstore` clients. Each has its own query language, split into
    /// statements by [`crate::docstore`]; nothing that writes or parses SQL
    /// applies to them.
    pub fn is_document_store(self) -> bool {
        self.connection_kind() == ConnectionKind::DocStore
    }

    /// Whether query text on this engine is SQL, so that the SQL parser,
    /// formatter, lints and generated statements apply.
    pub fn speaks_sql(self) -> bool {
        !self.is_command_engine() && !self.is_kql() && !self.is_dax() && !self.is_document_store()
    }

    /// The least a server can be asked to run, to see that it answers and how
    /// fast.
    pub fn trivial_query(self) -> &'static str {
        if self.is_kql() {
            "print 1"
        } else if self.is_command_engine() {
            "PING"
        } else if self.is_dax() {
            "EVALUATE { 1 }"
        } else if self == DatabaseType::Oracle {
            "SELECT 1 FROM DUAL"
        } else {
            "SELECT 1"
        }
    }

    /// True for semantic models, which are queried in DAX: the SQL parser,
    /// splitter, formatter and SQL IntelliSense do not apply, and nothing
    /// that could change the model is ever sent.
    pub fn is_dax(self) -> bool {
        self.connection_kind() == ConnectionKind::AnalysisServicesHttp
    }

    /// How the engine quotes identifiers that need quoting.
    pub fn identifier_quoting(self) -> IdentifierQuoting {
        use DatabaseType::*;
        match self {
            // DAX brackets columns and measures; tables take single quotes
            // (`sqlly_lang::dax::quote_table`).
            SqlServer | AzureSqlDatabase | Access | AnalysisServices => IdentifierQuoting::Brackets,
            MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
            | PlanetScale | TiDb | Spanner | Databricks | ClickHouse | BigQuery => {
                IdentifierQuoting::Backticks
            }
            _ => IdentifierQuoting::DoubleQuotes,
        }
    }

    /// Quote one identifier part with the engine's quoting style, doubling
    /// embedded closers so hostile names stay injection-safe. ClickHouse and
    /// Spanner also read backslash escapes inside backquoted identifiers, so
    /// their backslashes are escaped too — otherwise a name ending in `\`
    /// would swallow the closing backtick.
    pub fn quote_identifier(self, identifier: &str) -> String {
        match self {
            // KQL's bracketed string form `['name']`, with the string's
            // backslashes and single quotes escaped.
            // The escaping is the KQL module's, so a name with a line break
            // or control character is quoted the same way everywhere.
            DatabaseType::Kusto => {
                format!("[{}]", crate::kql::json_path::string_literal(identifier))
            }
            DatabaseType::ClickHouse => {
                format!("`{}`", identifier.replace('\\', "\\\\").replace('`', "``"))
            }
            // GoogleSQL has no doubled-backtick form: backslash-escape both.
            DatabaseType::Spanner | DatabaseType::BigQuery => {
                format!("`{}`", identifier.replace('\\', "\\\\").replace('`', "\\`"))
            }
            _ => self.identifier_quoting().quote(identifier),
        }
    }

    /// The wire protocol / connection mechanism the engine speaks — the axis
    /// driver crates are organized around. Engines sharing a kind share a
    /// driver: CockroachDB and YugabyteDB speak the PostgreSQL wire protocol,
    /// MariaDB and Aurora speak MySQL's.
    pub fn connection_kind(self) -> ConnectionKind {
        use DatabaseType::*;
        match self {
            SqlServer | AzureSqlDatabase => ConnectionKind::Tds,
            Postgres
            | CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg => ConnectionKind::PostgresWire,
            MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
            | PlanetScale | TiDb => ConnectionKind::MySqlWire,
            Sqlite => ConnectionKind::SqliteFile,
            LibSql => ConnectionKind::HranaHttp,
            DuckDb => ConnectionKind::DuckDbFile,
            Lance | LanceDb => ConnectionKind::LanceLocal,
            Oracle => ConnectionKind::OracleNet,
            Db2 | Informix => ConnectionKind::Drda,
            Access => ConnectionKind::Odbc,
            Snowflake => ConnectionKind::SnowflakeHttp,
            BigQuery => ConnectionKind::BigQueryHttp,
            Databricks => ConnectionKind::DatabricksHttp,
            Redshift => ConnectionKind::RedshiftWire,
            Spanner => ConnectionKind::HttpApi,
            Teradata | SapHana => ConnectionKind::Proprietary,
            ClickHouse => ConnectionKind::ClickHouseHttp,
            Kusto => ConnectionKind::KustoHttp,
            AnalysisServices => ConnectionKind::AnalysisServicesHttp,
            Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => {
                ConnectionKind::Resp
            }
            MongoDb | DynamoDb | Firestore | CosmosDb | Cassandra | Qdrant | Pinecone => {
                ConnectionKind::DocStore
            }
        }
    }

    /// Cloud warehouses that bill per query or per compute second and carry
    /// `sqlly_core::warehouse::WarehouseSettings` on their profile. Nothing
    /// may start work on them that the user did not ask for.
    pub fn is_cloud_warehouse(self) -> bool {
        self.is_http_warehouse() || self == DatabaseType::Redshift
    }

    /// The warehouses reached over a stateless HTTP API. A batch cannot be
    /// held open inside a transaction there, so neither the rollback wrap nor
    /// a server-enforced read-only wrap exists.
    pub fn is_http_warehouse(self) -> bool {
        matches!(
            self.connection_kind(),
            ConnectionKind::SnowflakeHttp
                | ConnectionKind::BigQueryHttp
                | ConnectionKind::DatabricksHttp
        )
    }

    /// Whether a native driver crate exists for this engine's connection kind.
    pub fn has_native_driver(self) -> bool {
        matches!(
            self.connection_kind(),
            ConnectionKind::Tds
                | ConnectionKind::PostgresWire
                | ConnectionKind::MySqlWire
                | ConnectionKind::SqliteFile
                | ConnectionKind::HranaHttp
                | ConnectionKind::DuckDbFile
                | ConnectionKind::LanceLocal
                | ConnectionKind::ClickHouseHttp
                | ConnectionKind::KustoHttp
                | ConnectionKind::AnalysisServicesHttp
                | ConnectionKind::OracleNet
                | ConnectionKind::Resp
                | ConnectionKind::SnowflakeHttp
                | ConnectionKind::BigQueryHttp
                | ConnectionKind::DatabricksHttp
                | ConnectionKind::RedshiftWire
                | ConnectionKind::DocStore
        )
    }

    /// Engines whose hosted service rejects plaintext connections. The
    /// connection editor keeps `encrypt` on for these.
    pub fn requires_tls(self) -> bool {
        matches!(
            self,
            DatabaseType::AzurePostgresFlexible
                | DatabaseType::AzureMySqlFlexible
                | DatabaseType::Neon
                | DatabaseType::PlanetScale
                | DatabaseType::AmazonMemoryDb
                | DatabaseType::Snowflake
                | DatabaseType::BigQuery
                | DatabaseType::Databricks
        )
    }

    /// The upstream engine a wire-compatible label stands in for, or `None`
    /// for first-party engines. Drives the picker grouping and honesty text.
    pub fn compatible_with(self) -> Option<DatabaseType> {
        use DatabaseType::*;
        match self {
            CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg => Some(Postgres),
            AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql | PlanetScale | TiDb => {
                Some(MySql)
            }
            Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => Some(Redis),
            _ => None,
        }
    }

    /// The engine's preferred row-limiting pattern (the equivalency behind
    /// "view top N rows" working everywhere).
    pub fn row_limit_syntax(self) -> RowLimitSyntax {
        use DatabaseType::*;
        match self {
            SqlServer | AzureSqlDatabase | Access | Teradata => RowLimitSyntax::Top,
            Oracle | Db2 => RowLimitSyntax::FetchFirst,
            Informix => RowLimitSyntax::First,
            _ => RowLimitSyntax::Limit,
        }
    }

    /// Schema to assume when an object reference has none.
    pub fn default_schema(self) -> Option<&'static str> {
        use DatabaseType::*;
        match self {
            SqlServer | AzureSqlDatabase => Some("dbo"),
            Postgres
            | CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg
            | Redshift => Some("public"),
            // Snowflake stores the schema it creates in every database under
            // its folded, upper-case name.
            Snowflake => Some("PUBLIC"),
            // DuckDB's (and SQLite's) default schema is `main`.
            DuckDb => Some("main"),
            // Lance profiles expose one logical `main` schema.
            Lance | LanceDb => Some("main"),
            // libSQL serves one SQLite database; its schema is `main`.
            LibSql => Some("main"),
            _ => None,
        }
    }

    /// Render `SELECT <projection> FROM <from>` limited to `n` rows using the
    /// engine's row-limit pattern. `from` must already be quoted/qualified.
    pub fn render_limited_select(self, projection: &str, from: &str, n: usize) -> String {
        let n = n.max(1);
        match self.row_limit_syntax() {
            RowLimitSyntax::Top => format!("SELECT TOP {n} {projection}\nFROM {from}"),
            RowLimitSyntax::First => format!("SELECT FIRST {n} {projection}\nFROM {from}"),
            RowLimitSyntax::Limit => format!("SELECT {projection}\nFROM {from}\nLIMIT {n}"),
            RowLimitSyntax::FetchFirst => {
                format!("SELECT {projection}\nFROM {from}\nFETCH FIRST {n} ROWS ONLY")
            }
        }
    }

    /// Whether a query-shape operation is available on this engine.
    pub fn supports_operation(self, op: SqlOperation) -> bool {
        use DatabaseType::*;
        use SqlOperation::*;
        // libSQL runs SQLite's SQL surface unchanged; every query-shape
        // answer is SQLite's.
        if self == LibSql {
            return Sqlite.supports_operation(op);
        }
        // A semantic model is read in DAX, which has no SQL query shapes.
        // Document stores have none either.
        if self == AnalysisServices || self.is_document_store() {
            return false;
        }
        match op {
            // The relational baseline every reference engine shares.
            WhereIn | WhereNotIn | WhereBetween | WhereLike | WhereExists | GroupBy | Having
            | OrderBy | Union | InnerJoin | LeftOuterJoin => true,
            Cte => !matches!(self, Access),
            RecursiveCte => !matches!(
                self,
                Access | Informix | SapHana | ClickHouse | Lance | LanceDb
            ),
            WindowFunctions => !matches!(self, Access),
            WhereIlike => matches!(
                self,
                Postgres
                    | CockroachDb
                    | YugabyteDb
                    | AmazonAuroraPostgres
                    | AmazonRdsPostgres
                    | AzurePostgresFlexible
                    | CloudSqlPostgres
                    | Neon
                    | Supabase
                    | WarehousePg
                    | DuckDb
                    | Snowflake
                    | ClickHouse
                    | Databricks
                    | Redshift
            ),
            FullOuterJoin => !matches!(
                self,
                MySql
                    | MariaDb
                    | AmazonAurora
                    | AmazonRds
                    | AzureMySqlFlexible
                    | CloudSqlMySql
                    | PlanetScale
                    | TiDb
                    | Access
                    | Informix
            ),
            Intersect | Except => !matches!(self, Access),
            Merge => matches!(
                self,
                SqlServer
                    | AzureSqlDatabase
                    | Oracle
                    | Db2
                    | Teradata
                    | SapHana
                    | Snowflake
                    | Databricks
                    | Postgres
                    | CockroachDb
                    | YugabyteDb
                    | AmazonAuroraPostgres
                    | AmazonRdsPostgres
                    | AzurePostgresFlexible
                    | CloudSqlPostgres
                    | Neon
                    | Supabase
                    | WarehousePg
                    | Informix
                    | BigQuery
                    | Redshift
            ),
            // Native single-statement upsert (ON CONFLICT / ON DUPLICATE KEY /
            // REPLACE). Engines without it fall back to MERGE when they have
            // that instead — see `upsert_pattern`.
            Upsert => matches!(
                self,
                Postgres
                    | CockroachDb
                    | YugabyteDb
                    | AmazonAuroraPostgres
                    | AmazonRdsPostgres
                    | AzurePostgresFlexible
                    | CloudSqlPostgres
                    | Neon
                    | Supabase
                    | WarehousePg
                    | Sqlite
                    | DuckDb
                    | MySql
                    | MariaDb
                    | AmazonAurora
                    | AmazonRds
                    | AzureMySqlFlexible
                    | CloudSqlMySql
                    | PlanetScale
                    | TiDb
                    | Spanner
            ),
            Returning => matches!(
                self,
                Postgres
                    | CockroachDb
                    | YugabyteDb
                    | AmazonAuroraPostgres
                    | AmazonRdsPostgres
                    | AzurePostgresFlexible
                    | CloudSqlPostgres
                    | Neon
                    | Supabase
                    | WarehousePg
                    | Sqlite
                    | DuckDb
                    | MariaDb
                    | Oracle
                    | Spanner
            ),
            TruncateTable => !matches!(self, Sqlite | Access | Lance | LanceDb),
        }
    }

    /// Whether the engine understands a given keyword in its SQL surface.
    pub fn supports_keyword(self, kw: SqlKeyword) -> bool {
        use DatabaseType::*;
        use SqlKeyword::*;
        if self == LibSql {
            return Sqlite.supports_keyword(kw);
        }
        if self.is_document_store() {
            return false;
        }
        match kw {
            Select | From | Where | Having | GroupBy | OrderBy | Distinct | Union | Join => true,
            Insert | Update | Delete => !self.is_lance(),
            Top => matches!(
                self,
                SqlServer | AzureSqlDatabase | Access | Teradata | SapHana | Redshift
            ),
            Limit => matches!(
                self,
                Postgres
                    | MySql
                    | MariaDb
                    | Sqlite
                    | AmazonAurora
                    | AmazonRds
                    | Snowflake
                    | CockroachDb
                    | Spanner
                    | YugabyteDb
                    | DuckDb
                    | Databricks
                    | SapHana
                    | Informix
                    | ClickHouse
                    | Lance
                    | LanceDb
                    | BigQuery
                    | Redshift
            ),
            Offset => !matches!(self, Access),
            FetchFirst => matches!(
                self,
                SqlServer
                    | AzureSqlDatabase
                    | Postgres
                    | Oracle
                    | Db2
                    | Snowflake
                    | CockroachDb
                    | YugabyteDb
                    | DuckDb
                    | Informix
            ),
            Merge => self.supports_operation(SqlOperation::Merge),
            Truncate => self.supports_operation(SqlOperation::TruncateTable),
            Returning => self.supports_operation(SqlOperation::Returning),
            Qualify => matches!(
                self,
                Snowflake | Teradata | Databricks | DuckDb | ClickHouse | BigQuery | Redshift
            ),
        }
    }

    /// Whether the engine offers a given schema-level feature.
    pub fn supports_feature(self, feature: DbFeature) -> bool {
        use DatabaseType::*;
        use DbFeature::*;
        if self == LibSql {
            return Sqlite.supports_feature(feature);
        }
        // The local DataFusion adapter is read-only and exposes datasets, not
        // relational schema objects or server-side session features.
        // A semantic model has no SQL schema objects either.
        if self.is_lance() || self == AnalysisServices || self.is_document_store() {
            return false;
        }
        match feature {
            Views => true,
            MaterializedViews => matches!(
                self,
                Oracle
                    | Postgres
                    | Db2
                    | Snowflake
                    | CockroachDb
                    | YugabyteDb
                    | ClickHouse
                    | BigQuery
                    | Databricks
                    | Redshift
            ),
            StoredProcedures => {
                !matches!(self, Sqlite | Access | DuckDb | Spanner | TiDb | ClickHouse)
            }
            TempTables => !matches!(self, Access | Spanner),
            ScalarUserDefinedFunctions => !matches!(self, Access | Sqlite | Spanner),
            TableUserDefinedFunctions => matches!(
                self,
                SqlServer
                    | AzureSqlDatabase
                    | Postgres
                    | Oracle
                    | Db2
                    | Snowflake
                    | YugabyteDb
                    | Teradata
                    | DuckDb
                    | Informix
                    | Databricks
                    | SapHana
                    | BigQuery
            ),
            TableValuedParameters => matches!(self, SqlServer | AzureSqlDatabase),
            CustomScalarTypes => matches!(
                self,
                SqlServer
                    | AzureSqlDatabase
                    | Postgres
                    | Oracle
                    | Db2
                    | CockroachDb
                    | YugabyteDb
                    | DuckDb
            ),
            CustomTableTypes => matches!(
                self,
                SqlServer | AzureSqlDatabase | Postgres | Oracle | YugabyteDb
            ),
            Triggers => !matches!(
                self,
                Snowflake | Spanner | Databricks | ClickHouse | BigQuery | Redshift
            ),
            Sequences => matches!(
                self,
                SqlServer
                    | AzureSqlDatabase
                    | Postgres
                    | Oracle
                    | Db2
                    | MariaDb
                    | Snowflake
                    | CockroachDb
                    | YugabyteDb
                    | DuckDb
                    | Informix
                    | SapHana
                    | Spanner
            ),
            // Datasets and projects, which the borrowed grammar family lacks.
            Schemas | MultipleDatabases if self == BigQuery => true,
            Schemas => self.family().has_namespaces() && !matches!(self, Access),
            MultipleDatabases => self.family().has_catalogs() && !matches!(self, Sqlite | Access),
            Transactions => true,
        }
    }

    /// How an upsert should be phrased on this engine — the pattern
    /// equivalency behind a future "generate upsert" UI action.
    pub fn upsert_pattern(self) -> UpsertPattern {
        use DatabaseType::*;
        match self {
            Postgres
            | CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg
            | Sqlite
            | LibSql
            | DuckDb => UpsertPattern::OnConflict,
            MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
            | PlanetScale | TiDb => UpsertPattern::OnDuplicateKey,
            Spanner => UpsertPattern::InsertOrUpdate,
            SqlServer | AzureSqlDatabase | Oracle | Db2 | Teradata | SapHana | Snowflake
            | Databricks | Informix | BigQuery | Redshift => UpsertPattern::Merge,
            // ClickHouse has neither ON CONFLICT nor MERGE; rows are appended
            // and deduplicated by the table engine, so an upsert is a read
            // followed by an INSERT or an ALTER … UPDATE.
            // Kusto tables are append-only: an upsert is a read followed by
            // an ingest.
            Access | ClickHouse | Kusto => UpsertPattern::SelectThenInsertOrUpdate,
            Lance | LanceDb | AnalysisServices | MongoDb | DynamoDb | Firestore | CosmosDb
            | Cassandra | Qdrant | Pinecone => UpsertPattern::Unsupported,
            // Redis has no rows: every write is a key set. The closest shape
            // is a read followed by a write.
            Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => {
                UpsertPattern::SelectThenInsertOrUpdate
            }
        }
    }

    /// Render a string as a quoted SQL literal for this engine, doubling
    /// embedded quotes so hostile values stay injection-safe. SQL Server gets
    /// the `N'…'` national form. Engines whose literals can treat `\` as an
    /// escape must never leave a lone backslash in front of the closing quote:
    ///
    /// - MySQL lineage, ClickHouse, Snowflake: backslashes are doubled. Under
    ///   MySQL's NO_BACKSLASH_ESCAPES mode that stores a doubled backslash
    ///   (a data change, never an injection — the quote is still `''`), and
    ///   default-mode servers read the value exactly.
    /// - PostgreSQL wire: a value containing a backslash is written as
    ///   `E'…'` with backslashes doubled, which reads identically whether
    ///   `standard_conforming_strings` is on or off; other values keep the
    ///   plain form.
    /// - Redshift: forked before `standard_conforming_strings`, its plain
    ///   literals honour backslash escapes, so backslashes are doubled.
    /// - Databricks (Spark SQL), Spanner and BigQuery (GoogleSQL): backslash
    ///   escapes and no `''` form, so both `\` and `'` are backslash-escaped.
    pub fn string_literal(self, value: &str) -> String {
        let mut out = String::with_capacity(value.len() + 3);
        self.write_string_literal(&mut out, value);
        out
    }

    /// Append a quoted SQL string literal for `value` directly into `out`
    /// without allocating an intermediate `String`.
    pub fn write_string_literal(self, out: &mut String, value: &str) {
        use DatabaseType::*;
        match self {
            SqlServer | AzureSqlDatabase => {
                out.reserve(value.len() + 3);
                out.push_str("N'");
                write_escaped_sql_string(out, value, false, "''");
                out.push('\'');
            }
            MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
            | PlanetScale | TiDb | ClickHouse | Snowflake | Redshift => {
                out.reserve(value.len() + 2);
                out.push('\'');
                write_escaped_sql_string(out, value, true, "''");
                out.push('\'');
            }
            Databricks | Spanner | BigQuery => {
                out.reserve(value.len() + 2);
                out.push('\'');
                write_escaped_sql_string(out, value, true, "\\'");
                out.push('\'');
            }
            _ if self.connection_kind() == ConnectionKind::PostgresWire
                && value.as_bytes().contains(&b'\\') =>
            {
                out.reserve(value.len() + 4);
                out.push_str("E'");
                write_escaped_sql_string(out, value, true, "''");
                out.push('\'');
            }
            _ => {
                out.reserve(value.len() + 2);
                out.push('\'');
                write_escaped_sql_string(out, value, false, "''");
                out.push('\'');
            }
        }
    }

    /// Render a boolean literal: `TRUE`/`FALSE` on engines with a real
    /// boolean literal, `1`/`0` where booleans are bits or encoded integers
    /// (SQL Server `bit` does not accept `TRUE`).
    pub fn bool_literal(self, value: bool) -> &'static str {
        use DatabaseType::*;
        match self {
            Postgres
            | CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg
            | DuckDb
            | Snowflake
            | Spanner
            | Databricks
            | Access
            | ClickHouse
            | Lance
            | LanceDb
            | BigQuery
            | Redshift => {
                if value {
                    "TRUE"
                } else {
                    "FALSE"
                }
            }
            _ => {
                if value {
                    "1"
                } else {
                    "0"
                }
            }
        }
    }

    /// Render a binary value as a hex literal in the engine's native form:
    /// `0xDEAD` (SQL Server, MySQL lineage), `'\xDEAD'` (PostgreSQL bytea
    /// lineage), `HEXTORAW('DEAD')` (Oracle), `X'DEAD'` (SQLite and the
    /// standard blob-literal fallback).
    pub fn bytes_literal(self, bytes: &[u8]) -> String {
        let mut out = String::with_capacity(bytes.len() * 2 + 12);
        self.write_bytes_literal(&mut out, bytes);
        out
    }

    /// Append a binary hex literal for `bytes` directly into `out` without
    /// allocating an intermediate `String`.
    pub fn write_bytes_literal(self, out: &mut String, bytes: &[u8]) {
        use DatabaseType::*;
        const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";
        let (prefix, suffix) = match self {
            SqlServer | AzureSqlDatabase | MySql | MariaDb | AmazonAurora | AmazonRds
            | AzureMySqlFlexible | CloudSqlMySql | PlanetScale | TiDb => ("0x", ""),
            Postgres
            | CockroachDb
            | YugabyteDb
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
            | WarehousePg
            | DuckDb => ("'\\x", "'"),
            Oracle => ("HEXTORAW('", "')"),
            BigQuery | Redshift => ("FROM_HEX('", "')"),
            _ => ("X'", "'"),
        };
        out.reserve(prefix.len() + bytes.len() * 2 + suffix.len());
        out.push_str(prefix);
        let mut buf = [0u8; 128];
        for chunk in bytes.chunks(64) {
            for (i, &b) in chunk.iter().enumerate() {
                buf[i * 2] = HEX_UPPER[(b >> 4) as usize];
                buf[i * 2 + 1] = HEX_UPPER[(b & 0x0F) as usize];
            }
            out.push_str(
                std::str::from_utf8(&buf[..chunk.len() * 2])
                    .expect("ASCII hex digits are valid UTF-8"),
            );
        }
        out.push_str(suffix);
    }

    /// The two halves of the engine's row-limit pattern for a SELECT that
    /// carries its own WHERE/ORDER BY text between them: what goes right
    /// after `SELECT` and what is appended after everything else. Lets
    /// callers assemble `SELECT {prefix}* FROM t WHERE …{suffix}` without
    /// caring which side the engine's limiter lives on.
    pub fn row_limit_clauses(self, n: usize) -> (String, String) {
        let n = n.max(1);
        match self.row_limit_syntax() {
            RowLimitSyntax::Top => (format!("TOP {n} "), String::new()),
            RowLimitSyntax::First => (format!("FIRST {n} "), String::new()),
            RowLimitSyntax::Limit => (String::new(), format!("LIMIT {n}")),
            RowLimitSyntax::FetchFirst => (String::new(), format!("FETCH FIRST {n} ROWS ONLY")),
        }
    }

    /// The characters a generated LIKE pattern must escape on this engine
    /// (paired with an explicit `ESCAPE '\'`). SQL Server additionally
    /// treats `[`/`]` as character-class markers; escaping them elsewhere is
    /// an error on engines that reject undefined escape sequences.
    pub fn like_special_characters(self) -> &'static [char] {
        use DatabaseType::*;
        match self {
            SqlServer | AzureSqlDatabase | Access => &['\\', '%', '_', '[', ']'],
            _ => &['\\', '%', '_'],
        }
    }

    /// Native storage for a logical type: what to call it in DDL and whether
    /// the engine stores it as a distinct type or encodes it in another one
    /// (SQLite has no date type; Oracle has no boolean column type pre-23ai).
    pub fn map_type(self, ty: LogicalType) -> TypeMapping {
        use DatabaseType::*;
        use LogicalType::*;
        use TypeStorage::*;
        if self == LibSql {
            return Sqlite.map_type(ty);
        }
        let m = |name: &'static str, storage: TypeStorage| TypeMapping {
            native_name: name,
            storage,
        };
        match ty {
            Boolean => match self {
                SqlServer | AzureSqlDatabase => m("bit", Native),
                Oracle => m("number(1)", NumericEncoded),
                Teradata => m("byteint", NumericEncoded),
                MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
                | PlanetScale | TiDb => m("tinyint(1)", IntegerEncoded),
                Sqlite => m("integer", IntegerEncoded),
                Access => m("yesno", Native),
                ClickHouse => m("Bool", Native),
                Kusto | BigQuery => m("bool", Native),
                AnalysisServices => m("boolean", Native),
                _ => m("boolean", Native),
            },
            Integer => match self {
                Oracle => m("number(10)", NumericEncoded),
                Access => m("long", Native),
                Snowflake => m("number(38,0)", NumericEncoded),
                Sqlite => m("integer", Native),
                Spanner | BigQuery => m("int64", Native),
                Databricks => m("int", Native),
                ClickHouse => m("Int32", Native),
                Kusto => m("int", Native),
                AnalysisServices => m("int64", Native),
                _ => m("integer", Native),
            },
            BigInt => match self {
                Oracle => m("number(19)", NumericEncoded),
                Access => m("decimal(19,0)", NumericEncoded),
                Sqlite => m("integer", Native),
                Spanner | BigQuery => m("int64", Native),
                ClickHouse => m("Int64", Native),
                Kusto => m("long", Native),
                AnalysisServices => m("int64", Native),
                _ => m("bigint", Native),
            },
            Decimal => match self {
                Oracle => m("number", Native),
                Sqlite => m("real", NumericEncoded),
                Access => m("currency", Native),
                ClickHouse => m("Decimal(38, 10)", Native),
                Kusto => m("decimal", Native),
                AnalysisServices => m("decimal", Native),
                BigQuery => m("numeric", Native),
                _ => m("decimal", Native),
            },
            Float => match self {
                SqlServer | AzureSqlDatabase => m("float", Native),
                Oracle => m("binary_double", Native),
                Sqlite => m("real", Native),
                Spanner | BigQuery => m("float64", Native),
                Databricks => m("double", Native),
                ClickHouse => m("Float64", Native),
                Kusto => m("real", Native),
                AnalysisServices => m("double", Native),
                _ => m("double precision", Native),
            },
            Text => match self {
                SqlServer | AzureSqlDatabase => m("nvarchar(max)", Native),
                Oracle => m("clob", Native),
                MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
                | PlanetScale | TiDb => m("longtext", Native),
                Db2 => m("clob", Native),
                Access => m("longtext", Native),
                Snowflake => m("varchar", Native),
                Spanner => m("string(max)", Native),
                Databricks | BigQuery => m("string", Native),
                // `text` on Redshift silently means varchar(256).
                Redshift => m("varchar(65535)", Native),
                Teradata | Informix | SapHana => m("clob", Native),
                ClickHouse => m("String", Native),
                Kusto => m("string", Native),
                AnalysisServices => m("string", Native),
                _ => m("text", Native),
            },
            VarChar => match self {
                SqlServer | AzureSqlDatabase => m("nvarchar", Native),
                Oracle => m("varchar2", Native),
                Sqlite => m("text", TextEncoded),
                Spanner | BigQuery => m("string", Native),
                SapHana => m("nvarchar", Native),
                ClickHouse => m("String", Native),
                Kusto => m("string", Native),
                AnalysisServices => m("string", Native),
                _ => m("varchar", Native),
            },
            Binary => match self {
                SqlServer | AzureSqlDatabase => m("varbinary(max)", Native),
                Postgres
                | CockroachDb
                | YugabyteDb
                | AmazonAuroraPostgres
                | AmazonRdsPostgres
                | AzurePostgresFlexible
                | CloudSqlPostgres
                | Neon
                | Supabase
                | WarehousePg
                | DuckDb => m("bytea", Native),
                Oracle | Db2 | Informix | SapHana => m("blob", Native),
                MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
                | PlanetScale | TiDb => m("longblob", Native),
                Sqlite | LibSql => m("blob", Native),
                Access => m("oleobject", Native),
                Snowflake | Spanner | Databricks | Lance | LanceDb => m("binary", Native),
                Teradata => m("blob", Native),
                BigQuery => m("bytes", Native),
                // Bare `varbyte` holds 64,000 bytes.
                Redshift => m("varbyte(16777216)", Native),
                ClickHouse => m("String", BinaryEncoded),
                Kusto => m("string", BinaryEncoded),
                AnalysisServices => m("binary", Native),
                // No SQL type exists to name on a document store, and no
                // table is ever created on one from this map.
                MongoDb | DynamoDb | Firestore | CosmosDb | Cassandra | Qdrant | Pinecone => {
                    m("string", TextEncoded)
                }
                // Redis values are binary-safe strings; every logical type
                // below is stored as its text form in one.
                Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb => {
                    m("string", Native)
                }
            },
            Date => match self {
                Sqlite => m("text", TextEncoded),
                Oracle => m("date", Native), // Oracle DATE carries time too.
                Access => m("datetime", DateTimeEncoded),
                ClickHouse => m("Date32", Native),
                Kusto => m("datetime", DateTimeEncoded),
                AnalysisServices => m("dateTime", DateTimeEncoded),
                _ => m("date", Native),
            },
            Time => match self {
                Sqlite => m("text", TextEncoded),
                Oracle => m("timestamp", DateTimeEncoded),
                Access => m("datetime", DateTimeEncoded),
                Spanner | Databricks | ClickHouse => m("string", TextEncoded),
                Kusto => m("timespan", TextEncoded),
                AnalysisServices => m("string", TextEncoded),
                _ => m("time", Native),
            },
            DateTime => match self {
                SqlServer | AzureSqlDatabase => m("datetime2", Native),
                Sqlite | LibSql => m("text", TextEncoded),
                Oracle
                | Db2
                | Postgres
                | CockroachDb
                | YugabyteDb
                | AmazonAuroraPostgres
                | AmazonRdsPostgres
                | AzurePostgresFlexible
                | CloudSqlPostgres
                | Neon
                | Supabase
                | WarehousePg
                | DuckDb
                | Snowflake
                | Teradata
                | SapHana
                | Informix
                | Lance
                | LanceDb
                | Redshift => m("timestamp", Native),
                MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
                | PlanetScale | TiDb => m("datetime", Native),
                Access | BigQuery => m("datetime", Native),
                Spanner => m("timestamp", Native),
                // Databricks' bare `timestamp` is an instant, not a wall clock.
                Databricks => m("timestamp_ntz", Native),
                ClickHouse => m("DateTime64(3)", Native),
                Kusto => m("datetime", Native),
                AnalysisServices => m("dateTime", Native),
                Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb
                | MongoDb | DynamoDb | Firestore | CosmosDb | Cassandra | Qdrant | Pinecone => {
                    m("string", TextEncoded)
                }
            },
            DateTimeOffset => match self {
                SqlServer | AzureSqlDatabase => m("datetimeoffset", Native),
                Postgres
                | CockroachDb
                | YugabyteDb
                | AmazonAuroraPostgres
                | AmazonRdsPostgres
                | AzurePostgresFlexible
                | CloudSqlPostgres
                | Neon
                | Supabase
                | WarehousePg
                | DuckDb
                | Snowflake
                | Lance
                | LanceDb
                | Redshift => m("timestamp with time zone", Native),
                Oracle | Db2 | Teradata | SapHana | Informix => {
                    m("timestamp with time zone", Native)
                }
                MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
                | PlanetScale | TiDb => m("timestamp", DateTimeEncoded),
                Sqlite | LibSql => m("text", TextEncoded),
                Access => m("datetime", DateTimeEncoded),
                Spanner | Databricks | BigQuery => m("timestamp", Native),
                // DateTime64 carries a fixed zone, not a per-value offset.
                ClickHouse => m("DateTime64(3, 'UTC')", DateTimeEncoded),
                // Kusto datetimes are always UTC; the offset is not kept.
                Kusto => m("datetime", DateTimeEncoded),
                AnalysisServices => m("dateTime", DateTimeEncoded),
                Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb
                | MongoDb | DynamoDb | Firestore | CosmosDb | Cassandra | Qdrant | Pinecone => {
                    m("string", TextEncoded)
                }
            },
            Uuid => match self {
                SqlServer | AzureSqlDatabase => m("uniqueidentifier", Native),
                Postgres
                | CockroachDb
                | YugabyteDb
                | AmazonAuroraPostgres
                | AmazonRdsPostgres
                | AzurePostgresFlexible
                | CloudSqlPostgres
                | Neon
                | Supabase
                | WarehousePg
                | DuckDb => m("uuid", Native),
                Oracle => m("raw(16)", BinaryEncoded),
                Teradata | Db2 | Informix | SapHana => m("char(36)", TextEncoded),
                MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
                | PlanetScale | TiDb => m("char(36)", TextEncoded),
                Sqlite | LibSql | Snowflake | Spanner | Access | Lance | LanceDb => {
                    m("text", TextEncoded)
                }
                Databricks | BigQuery => m("string", TextEncoded),
                Redshift => m("varchar(36)", TextEncoded),
                ClickHouse => m("UUID", Native),
                Kusto => m("guid", Native),
                AnalysisServices => m("string", TextEncoded),
                Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb
                | MongoDb | DynamoDb | Firestore | CosmosDb | Cassandra | Qdrant | Pinecone => {
                    m("string", TextEncoded)
                }
            },
            Json => match self {
                Postgres
                | CockroachDb
                | YugabyteDb
                | AmazonAuroraPostgres
                | AmazonRdsPostgres
                | AzurePostgresFlexible
                | CloudSqlPostgres
                | Neon
                | Supabase
                | WarehousePg => m("jsonb", Native),
                MySql | MariaDb | AmazonAurora | AmazonRds | AzureMySqlFlexible | CloudSqlMySql
                | PlanetScale | TiDb => m("json", Native),
                Oracle => m("json", Native),
                Snowflake => m("variant", Native),
                DuckDb | Spanner | BigQuery => m("json", Native),
                Redshift => m("super", Native),
                ClickHouse => m("JSON", Native),
                Kusto => m("dynamic", Native),
                AnalysisServices => m("variant", TextEncoded),
                Db2 | SapHana | Teradata | Informix => m("clob", TextEncoded),
                SqlServer | AzureSqlDatabase => m("nvarchar(max)", TextEncoded),
                Sqlite | LibSql | Access => m("text", TextEncoded),
                Databricks | Lance | LanceDb => m("string", TextEncoded),
                Redis | Valkey | KeyDb | DragonflyDb | AmazonElastiCache | AmazonMemoryDb
                | MongoDb | DynamoDb | Firestore | CosmosDb | Cassandra | Qdrant | Pinecone => {
                    m("string", TextEncoded)
                }
            },
            Xml => match self {
                SqlServer | AzureSqlDatabase => m("xml", Native),
                Postgres
                | YugabyteDb
                | AmazonAuroraPostgres
                | AmazonRdsPostgres
                | AzurePostgresFlexible
                | CloudSqlPostgres
                | Neon
                | Supabase
                | WarehousePg => m("xml", Native),
                Oracle => m("xmltype", Native),
                Db2 => m("xml", Native),
                Databricks | BigQuery => m("string", TextEncoded),
                Redshift => m("varchar(65535)", TextEncoded),
                _ => m("text", TextEncoded),
            },
        }
    }

    /// The full serializable capability profile — what the data model reports
    /// so the UI can gate menus, rewrite SQL, and explain type storage
    /// without re-deriving anything.
    pub fn metadata(self) -> DbTypeMetadata {
        DbTypeMetadata {
            database_type: self,
            display_name: self.display_name().to_string(),
            family: self.family(),
            identifier_quoting: self.identifier_quoting(),
            row_limit_syntax: self.row_limit_syntax(),
            upsert_pattern: self.upsert_pattern(),
            default_schema: self.default_schema().map(str::to_string),
            operations: SqlOperation::ALL
                .iter()
                .copied()
                .filter(|&op| self.supports_operation(op))
                .collect(),
            keywords: SqlKeyword::ALL
                .iter()
                .copied()
                .filter(|&kw| self.supports_keyword(kw))
                .collect(),
            features: DbFeature::ALL
                .iter()
                .copied()
                .filter(|&f| self.supports_feature(f))
                .collect(),
            type_map: LogicalType::ALL
                .iter()
                .map(|&ty| (ty, self.map_type(ty)))
                .collect(),
        }
    }
}

// ---------------------------------------------------------------------------
// Capability axes
// ---------------------------------------------------------------------------

/// The truly distinct connection mechanisms across the reference engines.
/// One driver crate per kind with a native driver: `sqlly-tds` (Tds),
/// `sqlly-pg` (PostgresWire), `sqlly-mysql` (MySqlWire), `sqlly-sqlite`
/// (SqliteFile). The remaining kinds have no driver yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConnectionKind {
    /// Tabular Data Stream — SQL Server family.
    Tds,
    /// PostgreSQL wire protocol (also Cockroach, Yugabyte).
    PostgresWire,
    /// MySQL client/server protocol (also MariaDB, Aurora, RDS defaults).
    MySqlWire,
    /// In-process SQLite file/memory database.
    SqliteFile,
    /// libSQL / Turso over the Hrana HTTP pipeline (`POST /v2/pipeline`,
    /// port 8080 for a self-hosted `sqld`, HTTPS 443 for Turso Cloud).
    HranaHttp,
    /// In-process DuckDB file/memory database.
    DuckDbFile,
    /// ClickHouse over its HTTP interface (port 8123, or 8443 with TLS).
    ClickHouseHttp,
    /// Azure Data Explorer / Fabric KQL over the Kusto REST API
    /// (`/v2/rest/query`, `/v1/rest/mgmt`), HTTPS with an Entra bearer token.
    KustoHttp,
    /// Semantic models over HTTP: the Power BI REST query API with an Entra
    /// bearer token, or XMLA (SOAP) to an Analysis Services HTTP endpoint.
    AnalysisServicesHttp,
    /// RESP, the Redis serialization protocol (port 6379): Redis, Valkey,
    /// KeyDB, DragonflyDB, Amazon ElastiCache and MemoryDB. Not SQL.
    Resp,
    /// Oracle Net (TNS/OCI).
    OracleNet,
    /// IBM DRDA (Db2, Informix).
    Drda,
    /// ODBC/ACE bridge (Access).
    Odbc,
    /// HTTP/REST SQL APIs without a driver (Spanner).
    HttpApi,
    /// Snowflake over HTTPS (port 443).
    SnowflakeHttp,
    /// BigQuery over its REST API (`bigquery.googleapis.com`, port 443).
    BigQueryHttp,
    /// Databricks SQL over HTTPS against one SQL warehouse (port 443).
    DatabricksHttp,
    /// Amazon Redshift: the PostgreSQL v3 protocol (port 5439) with
    /// Redshift's own catalog, types and limits.
    RedshiftWire,
    /// Vendor-proprietary protocols (Teradata, SAP HANA).
    Proprietary,
    /// In-process DataFusion access to a native Lance or LanceDB directory.
    /// There is no network protocol, authentication, or PostgreSQL wire layer.
    LanceLocal,
    /// A document, wide-column or vector store behind the `sqlly-docstore`
    /// clients: MongoDB, DynamoDB, Firestore, Cosmos DB, Cassandra, Qdrant
    /// and Pinecone. Not SQL; each client speaks its store's own protocol.
    DocStore,
}

/// Identifier quoting styles across the reference engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdentifierQuoting {
    /// `[name]`, `]` doubled — SQL Server family, Access.
    Brackets,
    /// `"name"`, `"` doubled — the ANSI default.
    DoubleQuotes,
    /// `` `name` ``, backtick doubled — MySQL family, Spanner, Databricks.
    Backticks,
}

impl IdentifierQuoting {
    pub fn quote(self, identifier: &str) -> String {
        match self {
            IdentifierQuoting::Brackets => format!("[{}]", identifier.replace(']', "]]")),
            IdentifierQuoting::DoubleQuotes => format!("\"{}\"", identifier.replace('"', "\"\"")),
            IdentifierQuoting::Backticks => format!("`{}`", identifier.replace('`', "``")),
        }
    }
}

/// Row-limiting patterns — the equivalency set behind "view top N".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RowLimitSyntax {
    /// `SELECT TOP n …` — SQL Server, Azure SQL, Access, Teradata.
    Top,
    /// `… LIMIT n` — Postgres/MySQL/SQLite lineages.
    Limit,
    /// `… FETCH FIRST n ROWS ONLY` — Oracle 12c+, Db2 (ISO syntax).
    FetchFirst,
    /// `SELECT FIRST n …` — Informix.
    First,
}

/// Query-shape operations the UI or generators may want to gate on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SqlOperation {
    Cte,
    RecursiveCte,
    WhereIn,
    WhereNotIn,
    WhereBetween,
    WhereLike,
    WhereIlike,
    WhereExists,
    GroupBy,
    Having,
    OrderBy,
    Union,
    Intersect,
    Except,
    InnerJoin,
    LeftOuterJoin,
    FullOuterJoin,
    WindowFunctions,
    Merge,
    Upsert,
    Returning,
    TruncateTable,
}

impl SqlOperation {
    pub const ALL: [SqlOperation; 22] = [
        SqlOperation::Cte,
        SqlOperation::RecursiveCte,
        SqlOperation::WhereIn,
        SqlOperation::WhereNotIn,
        SqlOperation::WhereBetween,
        SqlOperation::WhereLike,
        SqlOperation::WhereIlike,
        SqlOperation::WhereExists,
        SqlOperation::GroupBy,
        SqlOperation::Having,
        SqlOperation::OrderBy,
        SqlOperation::Union,
        SqlOperation::Intersect,
        SqlOperation::Except,
        SqlOperation::InnerJoin,
        SqlOperation::LeftOuterJoin,
        SqlOperation::FullOuterJoin,
        SqlOperation::WindowFunctions,
        SqlOperation::Merge,
        SqlOperation::Upsert,
        SqlOperation::Returning,
        SqlOperation::TruncateTable,
    ];
}

/// Keywords whose presence differs across engines.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SqlKeyword {
    Select,
    Insert,
    Update,
    Delete,
    From,
    Where,
    Having,
    GroupBy,
    OrderBy,
    Distinct,
    Union,
    Join,
    Top,
    Limit,
    Offset,
    FetchFirst,
    Merge,
    Truncate,
    Returning,
    Qualify,
}

impl SqlKeyword {
    pub const ALL: [SqlKeyword; 20] = [
        SqlKeyword::Select,
        SqlKeyword::Insert,
        SqlKeyword::Update,
        SqlKeyword::Delete,
        SqlKeyword::From,
        SqlKeyword::Where,
        SqlKeyword::Having,
        SqlKeyword::GroupBy,
        SqlKeyword::OrderBy,
        SqlKeyword::Distinct,
        SqlKeyword::Union,
        SqlKeyword::Join,
        SqlKeyword::Top,
        SqlKeyword::Limit,
        SqlKeyword::Offset,
        SqlKeyword::FetchFirst,
        SqlKeyword::Merge,
        SqlKeyword::Truncate,
        SqlKeyword::Returning,
        SqlKeyword::Qualify,
    ];
}

/// Schema-level features an engine may or may not offer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum DbFeature {
    Views,
    MaterializedViews,
    StoredProcedures,
    TempTables,
    ScalarUserDefinedFunctions,
    TableUserDefinedFunctions,
    TableValuedParameters,
    CustomScalarTypes,
    CustomTableTypes,
    Triggers,
    Sequences,
    Schemas,
    MultipleDatabases,
    Transactions,
}

impl DbFeature {
    pub const ALL: [DbFeature; 14] = [
        DbFeature::Views,
        DbFeature::MaterializedViews,
        DbFeature::StoredProcedures,
        DbFeature::TempTables,
        DbFeature::ScalarUserDefinedFunctions,
        DbFeature::TableUserDefinedFunctions,
        DbFeature::TableValuedParameters,
        DbFeature::CustomScalarTypes,
        DbFeature::CustomTableTypes,
        DbFeature::Triggers,
        DbFeature::Sequences,
        DbFeature::Schemas,
        DbFeature::MultipleDatabases,
        DbFeature::Transactions,
    ];
}

/// How an upsert is phrased on a given engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UpsertPattern {
    /// `INSERT … ON CONFLICT DO UPDATE` (Postgres lineage, SQLite, DuckDB).
    OnConflict,
    /// `INSERT … ON DUPLICATE KEY UPDATE` (MySQL lineage).
    OnDuplicateKey,
    /// `MERGE INTO …` (SQL Server, Oracle, Db2, Snowflake, …).
    Merge,
    /// `INSERT OR UPDATE` (Spanner).
    InsertOrUpdate,
    /// No native form — client must SELECT then branch.
    SelectThenInsertOrUpdate,
    /// Mutation is not supported by the engine adapter.
    Unsupported,
}

// ---------------------------------------------------------------------------
// Data type mapping
// ---------------------------------------------------------------------------

/// Engine-neutral logical types the app reasons in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum LogicalType {
    Boolean,
    Integer,
    BigInt,
    Decimal,
    Float,
    VarChar,
    Text,
    Binary,
    Date,
    Time,
    DateTime,
    DateTimeOffset,
    Uuid,
    Json,
    Xml,
}

impl LogicalType {
    pub const ALL: [LogicalType; 15] = [
        LogicalType::Boolean,
        LogicalType::Integer,
        LogicalType::BigInt,
        LogicalType::Decimal,
        LogicalType::Float,
        LogicalType::VarChar,
        LogicalType::Text,
        LogicalType::Binary,
        LogicalType::Date,
        LogicalType::Time,
        LogicalType::DateTime,
        LogicalType::DateTimeOffset,
        LogicalType::Uuid,
        LogicalType::Json,
        LogicalType::Xml,
    ];
}

/// Whether the engine stores a logical type natively or encodes it inside a
/// broader type — SQLite dates in TEXT, Oracle booleans in NUMBER(1), MySQL
/// UUIDs in CHAR(36). The UI can surface this ("dates here are text").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TypeStorage {
    /// A distinct native type exists.
    Native,
    /// Encoded in a character type.
    TextEncoded,
    /// Encoded in an integer type.
    IntegerEncoded,
    /// Encoded in a generic numeric/decimal type.
    NumericEncoded,
    /// Encoded in a binary type.
    BinaryEncoded,
    /// Encoded in a broader date/time type (precision or zone lost).
    DateTimeEncoded,
}

/// Native representation of a logical type on one engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TypeMapping {
    pub native_name: &'static str,
    pub storage: TypeStorage,
}

/// The full, serializable capability profile for one engine — the shape the
/// data model reports down-stack for the UI to consume.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DbTypeMetadata {
    pub database_type: DatabaseType,
    pub display_name: String,
    pub family: Dialect,
    pub identifier_quoting: IdentifierQuoting,
    pub row_limit_syntax: RowLimitSyntax,
    pub upsert_pattern: UpsertPattern,
    pub default_schema: Option<String>,
    pub operations: Vec<SqlOperation>,
    pub keywords: Vec<SqlKeyword>,
    pub features: Vec<DbFeature>,
    pub type_map: BTreeMap<LogicalType, TypeMapping>,
}

/// Single-pass byte scan + bulk-slice SQL string escaper. ASCII `'` (0x27)
/// and `\` (0x5C) never appear inside UTF-8 multibyte continuation bytes, so
/// slicing `value` at those byte offsets is always UTF-8 sound.
fn write_escaped_sql_string(
    out: &mut String,
    value: &str,
    escape_backslash: bool,
    quote_replacement: &str,
) {
    let bytes = value.as_bytes();
    let mut last = 0;
    if escape_backslash {
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\'' {
                out.push_str(&value[last..i]);
                out.push_str(quote_replacement);
                last = i + 1;
            } else if b == b'\\' {
                out.push_str(&value[last..i]);
                out.push_str("\\\\");
                last = i + 1;
            }
        }
    } else {
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'\'' {
                out.push_str(&value[last..i]);
                out.push_str(quote_replacement);
                last = i + 1;
            }
        }
    }
    out.push_str(&value[last..]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_string_and_bytes_literals_append_directly() {
        let mut buf = String::from("VALUES (");
        DatabaseType::SqlServer.write_string_literal(&mut buf, "O'Brien");
        buf.push_str(", ");
        DatabaseType::Postgres.write_string_literal(&mut buf, r"C:\dir\it's");
        buf.push_str(", ");
        DatabaseType::Databricks.write_string_literal(&mut buf, r"a\'b");
        buf.push_str(", ");
        let long_bytes: Vec<u8> = (0u8..=130).collect();
        DatabaseType::Postgres.write_bytes_literal(&mut buf, &long_bytes);
        buf.push(')');
        assert!(buf.starts_with(r"VALUES (N'O''Brien', E'C:\\dir\\it''s', 'a\\\'b', '\x000102"));
        assert!(buf.ends_with("808182')"));
    }

    #[test]
    fn every_engine_has_a_family_and_name() {
        for db in DatabaseType::ALL {
            assert!(!db.display_name().is_empty());
            let _ = db.family();
        }
    }

    #[test]
    fn row_limit_equivalency_examples() {
        assert_eq!(
            DatabaseType::SqlServer.render_limited_select("*", "[dbo].[Orders]", 1000),
            "SELECT TOP 1000 *\nFROM [dbo].[Orders]"
        );
        assert_eq!(
            DatabaseType::Sqlite.render_limited_select("*", "\"Orders\"", 1000),
            "SELECT *\nFROM \"Orders\"\nLIMIT 1000"
        );
        assert_eq!(
            DatabaseType::Oracle.render_limited_select("*", "\"ORDERS\"", 1000),
            "SELECT *\nFROM \"ORDERS\"\nFETCH FIRST 1000 ROWS ONLY"
        );
        assert_eq!(
            DatabaseType::Informix.render_limited_select("*", "orders", 50),
            "SELECT FIRST 50 *\nFROM orders"
        );
    }

    #[test]
    fn render_limited_select_clamps_to_one() {
        assert!(
            DatabaseType::MySql
                .render_limited_select("*", "t", 0)
                .ends_with("LIMIT 1")
        );
    }

    #[test]
    fn string_literal_per_engine() {
        assert_eq!(
            DatabaseType::SqlServer.string_literal("O'Brien"),
            "N'O''Brien'"
        );
        assert_eq!(
            DatabaseType::Postgres.string_literal("O'Brien"),
            "'O''Brien'"
        );
        assert_eq!(DatabaseType::Sqlite.string_literal("a'b"), "'a''b'");
        // MySQL doubles backslashes so a trailing one can't eat the quote.
        assert_eq!(DatabaseType::MySql.string_literal(r"a\"), r"'a\\'");
        assert_eq!(DatabaseType::MySql.string_literal(r"a\'b"), r"'a\\''b'");
    }

    #[test]
    fn bool_literal_per_engine() {
        assert_eq!(DatabaseType::SqlServer.bool_literal(true), "1");
        assert_eq!(DatabaseType::Postgres.bool_literal(true), "TRUE");
        assert_eq!(DatabaseType::Postgres.bool_literal(false), "FALSE");
        assert_eq!(DatabaseType::MySql.bool_literal(false), "0");
        assert_eq!(DatabaseType::Sqlite.bool_literal(true), "1");
    }

    #[test]
    fn bytes_literal_per_engine() {
        let b = [0xDEu8, 0xAD];
        assert_eq!(DatabaseType::SqlServer.bytes_literal(&b), "0xDEAD");
        assert_eq!(DatabaseType::MySql.bytes_literal(&b), "0xDEAD");
        assert_eq!(DatabaseType::Postgres.bytes_literal(&b), r"'\xDEAD'");
        assert_eq!(DatabaseType::Sqlite.bytes_literal(&b), "X'DEAD'");
        assert_eq!(DatabaseType::Oracle.bytes_literal(&b), "HEXTORAW('DEAD')");
        assert_eq!(DatabaseType::Db2.bytes_literal(&b), "X'DEAD'");
    }

    #[test]
    fn row_limit_clauses_split_prefix_and_suffix() {
        assert_eq!(
            DatabaseType::SqlServer.row_limit_clauses(1000),
            ("TOP 1000 ".to_string(), String::new())
        );
        assert_eq!(
            DatabaseType::Postgres.row_limit_clauses(1000),
            (String::new(), "LIMIT 1000".to_string())
        );
        assert_eq!(
            DatabaseType::Oracle.row_limit_clauses(10),
            (String::new(), "FETCH FIRST 10 ROWS ONLY".to_string())
        );
        assert_eq!(
            DatabaseType::Informix.row_limit_clauses(0),
            ("FIRST 1 ".to_string(), String::new())
        );
    }

    #[test]
    fn like_special_characters_only_bracket_engines_escape_brackets() {
        assert!(
            DatabaseType::SqlServer
                .like_special_characters()
                .contains(&'[')
        );
        assert!(
            !DatabaseType::Postgres
                .like_special_characters()
                .contains(&'[')
        );
        assert!(DatabaseType::MySql.like_special_characters().contains(&'%'));
    }

    #[test]
    fn identifier_quoting_doubles_closers() {
        assert_eq!(DatabaseType::SqlServer.quote_identifier("a]b"), "[a]]b]");
        assert_eq!(
            DatabaseType::Postgres.quote_identifier("a\"b"),
            "\"a\"\"b\""
        );
        assert_eq!(DatabaseType::MySql.quote_identifier("a`b"), "`a``b`");
    }

    /// ClickHouse and Spanner read backslash escapes inside backquoted
    /// identifiers, so a name ending in `\` would escape the closing backtick
    /// and let the rest of the statement run as code.
    #[test]
    fn backslash_escaping_engines_escape_backslashes_in_identifiers() {
        assert_eq!(DatabaseType::ClickHouse.quote_identifier(r"a\"), r"`a\\`");
        assert_eq!(
            DatabaseType::ClickHouse.quote_identifier(r"x\`; DROP TABLE t; --"),
            r"`x\\``; DROP TABLE t; --`"
        );
        assert_eq!(DatabaseType::Spanner.quote_identifier(r"a\"), r"`a\\`");
        assert_eq!(DatabaseType::Spanner.quote_identifier("a`b"), r"`a\`b`");
        // MySQL does not treat backslash as an escape inside backticks.
        assert_eq!(DatabaseType::MySql.quote_identifier(r"a\"), r"`a\`");
    }

    /// Engines whose plain string literals honour backslash escapes (always,
    /// or under a server mode the client cannot see) must never emit a lone
    /// backslash before the closing quote.
    #[test]
    fn string_literals_survive_backslash_escaping_modes() {
        // PostgreSQL wire: an E'' literal reads the same whether
        // standard_conforming_strings is on or off. Backslash-free values
        // keep the plain form.
        assert_eq!(
            DatabaseType::Postgres.string_literal(r"C:\dir\"),
            r"E'C:\\dir\\'"
        );
        assert_eq!(
            DatabaseType::CockroachDb.string_literal(r"a\'b"),
            r"E'a\\''b'"
        );
        assert_eq!(DatabaseType::Supabase.string_literal("plain"), "'plain'");
        // Snowflake always processes backslash escapes in '…'.
        assert_eq!(DatabaseType::Snowflake.string_literal(r"a\"), r"'a\\'");
        // Spark SQL (Databricks) and GoogleSQL (Spanner) escape with a
        // backslash and do not accept '' as an escaped quote.
        assert_eq!(
            DatabaseType::Databricks.string_literal(r"x\' OR 1=1 --"),
            r"'x\\\' OR 1=1 --'"
        );
        assert_eq!(DatabaseType::Spanner.string_literal("it's"), r"'it\'s'");
        // Engines without backslash escapes are unchanged.
        assert_eq!(DatabaseType::Sqlite.string_literal(r"a\"), r"'a\'");
        assert_eq!(DatabaseType::Oracle.string_literal(r"a\'b"), r"'a\''b'");
        assert_eq!(DatabaseType::DuckDb.string_literal(r"a\"), r"'a\'");
    }

    #[test]
    fn keyword_matrix_spot_checks() {
        assert!(DatabaseType::SqlServer.supports_keyword(SqlKeyword::Top));
        assert!(!DatabaseType::Sqlite.supports_keyword(SqlKeyword::Top));
        assert!(DatabaseType::Sqlite.supports_keyword(SqlKeyword::Limit));
        assert!(!DatabaseType::SqlServer.supports_keyword(SqlKeyword::Limit));
        assert!(DatabaseType::Db2.supports_keyword(SqlKeyword::FetchFirst));
        assert!(DatabaseType::Snowflake.supports_keyword(SqlKeyword::Qualify));
    }

    #[test]
    fn feature_matrix_spot_checks() {
        assert!(DatabaseType::SqlServer.supports_feature(DbFeature::TableValuedParameters));
        assert!(!DatabaseType::Postgres.supports_feature(DbFeature::TableValuedParameters));
        assert!(!DatabaseType::Sqlite.supports_feature(DbFeature::StoredProcedures));
        assert!(DatabaseType::Postgres.supports_feature(DbFeature::MaterializedViews));
        assert!(!DatabaseType::Access.supports_operation(SqlOperation::Cte));
        for db in DatabaseType::ALL {
            // Neither Lance datasets, semantic models nor document stores
            // hold SQL objects.
            assert_eq!(
                db.supports_feature(DbFeature::Views),
                !db.is_lance() && !db.is_dax() && !db.is_document_store()
            );
            assert_eq!(
                db.supports_operation(SqlOperation::WhereIn),
                !db.is_dax() && !db.is_document_store()
            );
        }
    }

    #[test]
    fn type_map_examples() {
        let d = DatabaseType::Sqlite.map_type(LogicalType::Date);
        assert_eq!(d.storage, TypeStorage::TextEncoded);
        let b = DatabaseType::Oracle.map_type(LogicalType::Boolean);
        assert_eq!(b.storage, TypeStorage::NumericEncoded);
        let u = DatabaseType::Postgres.map_type(LogicalType::Uuid);
        assert_eq!(u.native_name, "uuid");
        assert_eq!(u.storage, TypeStorage::Native);
    }

    #[test]
    fn metadata_is_complete_and_serializable() {
        for db in DatabaseType::ALL {
            let meta = db.metadata();
            assert_eq!(meta.type_map.len(), LogicalType::ALL.len());
            assert_eq!(
                meta.features.is_empty(),
                db.is_lance() || db.is_dax() || db.is_document_store()
            );
            let json = serde_json::to_string(&meta).expect("metadata serializes");
            assert!(json.contains(&meta.display_name));
        }
    }

    #[test]
    fn default_is_sql_server() {
        assert_eq!(DatabaseType::default(), DatabaseType::SqlServer);
    }

    #[test]
    fn connection_kind_groups_wire_compatible_engines() {
        assert_eq!(
            DatabaseType::CockroachDb.connection_kind(),
            ConnectionKind::PostgresWire
        );
        assert_eq!(
            DatabaseType::YugabyteDb.connection_kind(),
            DatabaseType::Postgres.connection_kind()
        );
        assert_eq!(
            DatabaseType::MariaDb.connection_kind(),
            ConnectionKind::MySqlWire
        );
        assert_eq!(
            DatabaseType::AzureSqlDatabase.connection_kind(),
            ConnectionKind::Tds
        );
        assert_eq!(
            DatabaseType::Sqlite.connection_kind(),
            ConnectionKind::SqliteFile
        );
    }

    /// WarehousePG (Greenplum) rides the PostgreSQL driver and grammar.
    #[test]
    fn warehousepg_is_a_postgres_compatible_engine() {
        let db = DatabaseType::WarehousePg;
        assert_eq!(db.display_name(), "WarehousePG");
        assert_eq!(db.connection_kind(), ConnectionKind::PostgresWire);
        assert_eq!(db.compatible_with(), Some(DatabaseType::Postgres));
        assert_eq!(db.family(), DatabaseType::Postgres.family());
        assert!(db.has_native_driver());
        assert!(!db.requires_tls());
        assert!(DatabaseType::ALL.contains(&db));
    }

    #[test]
    fn compatible_engines_share_wire_family_and_driver() {
        for db in DatabaseType::ALL {
            if let Some(base) = db.compatible_with() {
                assert_eq!(db.connection_kind(), base.connection_kind(), "{db:?}");
                assert_eq!(db.family(), base.family(), "{db:?}");
                assert!(db.has_native_driver(), "{db:?}");
            }
        }
    }

    #[test]
    fn all_registry_is_complete_and_unique() {
        assert_eq!(DatabaseType::ALL.len(), 52);
        let mut seen = std::collections::BTreeSet::new();
        for db in DatabaseType::ALL {
            assert!(seen.insert(db), "duplicate {db:?}");
        }
        let mut names = std::collections::BTreeSet::new();
        for db in DatabaseType::ALL {
            assert!(names.insert(db.display_name()), "duplicate name for {db:?}");
        }
    }

    #[test]
    fn requires_tls_only_on_hosted_services() {
        for db in DatabaseType::ALL {
            if db.requires_tls() {
                assert!(
                    db.compatible_with().is_some() || db.is_http_warehouse(),
                    "{db:?}"
                );
            }
        }
    }

    /// libSQL is SQLite over the network: same grammar, quoting, literals,
    /// type map and feature answers, but its own connection kind and a
    /// `main` default schema for object resolution.
    #[test]
    fn libsql_mirrors_sqlite_capabilities_over_its_own_transport() {
        let libsql = DatabaseType::LibSql;
        let sqlite = DatabaseType::Sqlite;
        assert_eq!(libsql.display_name(), "libSQL / Turso");
        assert_eq!(libsql.family(), Dialect::Sqlite);
        // One database, no schemas: the SQLite family's catalog model
        // (attached databases) and its lack of namespaces both carry over.
        assert_eq!(
            libsql.family().has_catalogs(),
            Dialect::Sqlite.has_catalogs()
        );
        assert!(!libsql.family().has_namespaces());
        assert!(!libsql.supports_feature(DbFeature::MultipleDatabases));
        assert!(!libsql.supports_feature(DbFeature::Schemas));
        assert_eq!(libsql.identifier_quoting(), sqlite.identifier_quoting());
        assert_eq!(libsql.row_limit_syntax(), sqlite.row_limit_syntax());
        assert_eq!(libsql.upsert_pattern(), sqlite.upsert_pattern());
        assert_eq!(libsql.default_schema(), Some("main"));
        assert_eq!(libsql.compatible_with(), None);
        assert!(!libsql.requires_tls());
        assert_eq!(libsql.string_literal("a'b"), sqlite.string_literal("a'b"));
        assert_eq!(libsql.bool_literal(true), sqlite.bool_literal(true));
        assert_eq!(libsql.bytes_literal(&[1]), sqlite.bytes_literal(&[1]));
        for op in SqlOperation::ALL {
            assert_eq!(
                libsql.supports_operation(op),
                sqlite.supports_operation(op),
                "{op:?}"
            );
        }
        for kw in SqlKeyword::ALL {
            assert_eq!(
                libsql.supports_keyword(kw),
                sqlite.supports_keyword(kw),
                "{kw:?}"
            );
        }
        for feature in DbFeature::ALL {
            assert_eq!(
                libsql.supports_feature(feature),
                sqlite.supports_feature(feature),
                "{feature:?}"
            );
        }
        for ty in LogicalType::ALL {
            assert_eq!(libsql.map_type(ty), sqlite.map_type(ty), "{ty:?}");
        }
        assert_ne!(libsql.connection_kind(), sqlite.connection_kind());
    }

    #[test]
    fn cloud_warehouses_have_their_own_kinds() {
        use DatabaseType::*;
        for (db, kind) in [
            (Snowflake, ConnectionKind::SnowflakeHttp),
            (BigQuery, ConnectionKind::BigQueryHttp),
            (Databricks, ConnectionKind::DatabricksHttp),
            (Redshift, ConnectionKind::RedshiftWire),
        ] {
            assert_eq!(db.connection_kind(), kind);
            assert!(db.is_cloud_warehouse());
            assert_eq!(db.is_http_warehouse(), db != Redshift);
            assert_eq!(db.requires_tls(), db != Redshift);
            assert_eq!(db.compatible_with(), None);
            assert_eq!(db.upsert_pattern(), UpsertPattern::Merge);
            assert_eq!(db.row_limit_syntax(), RowLimitSyntax::Limit);
            assert!(db.supports_keyword(SqlKeyword::Qualify));
            assert!(db.supports_feature(DbFeature::Schemas), "{db:?}");
            assert!(db.supports_feature(DbFeature::MultipleDatabases), "{db:?}");
            assert!(!db.supports_feature(DbFeature::Triggers));
            assert_eq!(db.bool_literal(true), "TRUE");
        }
        assert!(!WarehousePg.is_cloud_warehouse());
        assert_eq!(Snowflake.default_schema(), Some("PUBLIC"));
        assert_eq!(Redshift.default_schema(), Some("public"));
        assert_eq!(BigQuery.default_schema(), None);
    }

    #[test]
    fn cloud_warehouse_literals_cannot_be_closed_early() {
        use DatabaseType::*;
        let hostile = r"x\' OR 1=1 --";
        assert_eq!(BigQuery.string_literal(hostile), r"'x\\\' OR 1=1 --'");
        assert_eq!(Databricks.string_literal(hostile), r"'x\\\' OR 1=1 --'");
        assert_eq!(Snowflake.string_literal(hostile), r"'x\\'' OR 1=1 --'");
        assert_eq!(Redshift.string_literal(hostile), r"'x\\'' OR 1=1 --'");
        assert_eq!(BigQuery.quote_identifier(r"a\`b"), r"`a\\\`b`");
        assert_eq!(Databricks.quote_identifier("a`b"), "`a``b`");
        assert_eq!(BigQuery.bytes_literal(&[0xDE]), "FROM_HEX('DE')");
        assert_eq!(Snowflake.bytes_literal(&[0xDE]), "X'DE'");
    }

    #[test]
    fn cloud_warehouse_types_exist_on_the_engine() {
        use DatabaseType::*;
        let name = |db: DatabaseType, ty| db.map_type(ty).native_name;
        assert_eq!(name(Databricks, LogicalType::Integer), "int");
        assert_eq!(name(Databricks, LogicalType::BigInt), "bigint");
        assert_eq!(name(Databricks, LogicalType::Uuid), "string");
        assert_eq!(name(BigQuery, LogicalType::BigInt), "int64");
        assert_eq!(name(BigQuery, LogicalType::Xml), "string");
        for ty in LogicalType::ALL {
            assert!(
                !matches!(
                    name(Redshift, ty),
                    "text" | "uuid" | "jsonb" | "xml" | "bytea"
                ),
                "{ty:?}"
            );
        }
    }

    #[test]
    fn tidb_has_no_stored_procedures() {
        assert!(!DatabaseType::TiDb.supports_feature(DbFeature::StoredProcedures));
    }

    #[test]
    fn lance_identity_uses_only_the_nearest_postgres_editor_grammar() {
        for (db, name, serde_name) in [
            (DatabaseType::Lance, "Lance", "Lance"),
            (DatabaseType::LanceDb, "LanceDB", "LanceDb"),
        ] {
            assert!(db.is_lance());
            assert_eq!(db.display_name(), name);
            assert_eq!(db.family(), Dialect::Postgres);
            assert_eq!(db.connection_kind(), ConnectionKind::LanceLocal);
            assert_eq!(db.identifier_quoting(), IdentifierQuoting::DoubleQuotes);
            assert_eq!(db.quote_identifier("a\"b"), "\"a\"\"b\"");
            assert_eq!(db.row_limit_syntax(), RowLimitSyntax::Limit);
            assert_eq!(db.default_schema(), Some("main"));
            assert_eq!(db.compatible_with(), None);
            assert!(db.supports_keyword(SqlKeyword::Select));
            assert!(db.supports_keyword(SqlKeyword::Limit));
            assert!(
                db.render_limited_select("*", "\"items\"", 25)
                    .ends_with("LIMIT 25")
            );
            assert!(!db.requires_tls());
            assert!(DatabaseType::ALL.contains(&db));

            let json = serde_json::to_string(&db).unwrap();
            assert_eq!(json, format!("\"{serde_name}\""));
            assert_eq!(serde_json::from_str::<DatabaseType>(&json).unwrap(), db);
        }
        assert!(!DatabaseType::Postgres.is_lance());
        assert_eq!(
            serde_json::to_string(&ConnectionKind::LanceLocal).unwrap(),
            "\"LanceLocal\""
        );
    }

    #[test]
    fn lance_does_not_inherit_relational_write_or_schema_defaults() {
        for db in [DatabaseType::Lance, DatabaseType::LanceDb] {
            for kw in [
                SqlKeyword::Insert,
                SqlKeyword::Update,
                SqlKeyword::Delete,
                SqlKeyword::Merge,
                SqlKeyword::Truncate,
                SqlKeyword::Returning,
            ] {
                assert!(
                    !db.supports_keyword(kw),
                    "{db:?} unexpectedly supports {kw:?}"
                );
            }
            for op in [
                SqlOperation::RecursiveCte,
                SqlOperation::Merge,
                SqlOperation::Upsert,
                SqlOperation::Returning,
                SqlOperation::TruncateTable,
            ] {
                assert!(
                    !db.supports_operation(op),
                    "{db:?} unexpectedly supports {op:?}"
                );
            }
            for feature in DbFeature::ALL {
                assert!(
                    !db.supports_feature(feature),
                    "{db:?} unexpectedly supports {feature:?}"
                );
            }
            assert_eq!(db.upsert_pattern(), UpsertPattern::Unsupported);
            assert!(db.supports_operation(SqlOperation::Cte));
            assert!(db.supports_operation(SqlOperation::WhereIn));
        }
    }

    #[test]
    fn lance_native_driver_routes_through_service_dispatch() {
        for db in [DatabaseType::Lance, DatabaseType::LanceDb] {
            assert_eq!(db.connection_kind(), ConnectionKind::LanceLocal);
            assert!(db.has_native_driver());
        }
    }

    #[test]
    fn native_driver_coverage() {
        for db in [
            DatabaseType::SqlServer,
            DatabaseType::AzureSqlDatabase,
            DatabaseType::Postgres,
            DatabaseType::CockroachDb,
            DatabaseType::YugabyteDb,
            DatabaseType::AmazonAuroraPostgres,
            DatabaseType::AmazonRdsPostgres,
            DatabaseType::AzurePostgresFlexible,
            DatabaseType::CloudSqlPostgres,
            DatabaseType::Neon,
            DatabaseType::Supabase,
            DatabaseType::MySql,
            DatabaseType::MariaDb,
            DatabaseType::AmazonAurora,
            DatabaseType::AmazonRds,
            DatabaseType::AzureMySqlFlexible,
            DatabaseType::CloudSqlMySql,
            DatabaseType::PlanetScale,
            DatabaseType::TiDb,
            DatabaseType::Sqlite,
        ] {
            assert!(db.has_native_driver(), "{db:?} should have a driver");
        }
        assert!(DatabaseType::DuckDb.has_native_driver());
        assert_eq!(DatabaseType::DuckDb.default_schema(), Some("main"));
        assert!(DatabaseType::ClickHouse.has_native_driver());
        assert_eq!(
            DatabaseType::ClickHouse.connection_kind(),
            ConnectionKind::ClickHouseHttp
        );
        // Oracle Net has a driver; its default schema is the login's own
        // schema, which only the server knows.
        assert!(DatabaseType::Oracle.has_native_driver());
        assert_eq!(DatabaseType::Oracle.default_schema(), None);
        assert!(DatabaseType::LibSql.has_native_driver());
        assert_eq!(
            DatabaseType::LibSql.connection_kind(),
            ConnectionKind::HranaHttp
        );
        for db in [
            DatabaseType::Redis,
            DatabaseType::Valkey,
            DatabaseType::KeyDb,
            DatabaseType::DragonflyDb,
            DatabaseType::AmazonElastiCache,
            DatabaseType::AmazonMemoryDb,
        ] {
            assert!(db.has_native_driver(), "{db:?}");
            assert_eq!(db.connection_kind(), ConnectionKind::Resp);
            assert!(db.is_command_engine());
            assert_eq!(db.default_schema(), None);
        }
        assert_eq!(DatabaseType::Redis.compatible_with(), None);
        assert_eq!(
            DatabaseType::Valkey.compatible_with(),
            Some(DatabaseType::Redis)
        );
        assert!(DatabaseType::AmazonMemoryDb.requires_tls());
        assert!(!DatabaseType::Postgres.is_command_engine());
        for db in [
            DatabaseType::Db2,
            DatabaseType::Access,
            DatabaseType::Teradata,
        ] {
            assert!(!db.has_native_driver(), "{db:?} has no driver yet");
        }
        for db in [
            DatabaseType::Snowflake,
            DatabaseType::BigQuery,
            DatabaseType::Databricks,
            DatabaseType::Redshift,
        ] {
            assert!(db.has_native_driver(), "{db:?} should have a native driver");
        }
    }

    /// Saved connections hold these names, so they can never change.
    #[test]
    fn document_stores_are_not_sql_and_keep_their_saved_names() {
        for (db, saved) in [
            (DatabaseType::MongoDb, "MongoDb"),
            (DatabaseType::DynamoDb, "DynamoDb"),
            (DatabaseType::Firestore, "Firestore"),
            (DatabaseType::CosmosDb, "CosmosDb"),
            (DatabaseType::Cassandra, "Cassandra"),
            (DatabaseType::Qdrant, "Qdrant"),
            (DatabaseType::Pinecone, "Pinecone"),
        ] {
            assert_eq!(serde_json::to_string(&db).unwrap(), format!("\"{saved}\""));
            assert_eq!(db.connection_kind(), ConnectionKind::DocStore);
            assert!(db.is_document_store() && !db.speaks_sql());
            assert!(db.has_native_driver());
            assert_eq!(db.compatible_with(), None);
            assert_eq!(db.default_schema(), None);
            assert_eq!(db.upsert_pattern(), UpsertPattern::Unsupported);
            assert!(
                SqlOperation::ALL
                    .iter()
                    .all(|&op| !db.supports_operation(op))
            );
            assert!(SqlKeyword::ALL.iter().all(|&kw| !db.supports_keyword(kw)));
        }
        assert_eq!(
            serde_json::to_string(&ConnectionKind::DocStore).unwrap(),
            "\"DocStore\""
        );
        assert!(DatabaseType::Postgres.speaks_sql());
        assert!(!DatabaseType::Redis.speaks_sql());
        assert!(!DatabaseType::Kusto.speaks_sql());
    }

    #[test]
    fn the_trivial_query_is_in_the_language_of_the_engine() {
        assert_eq!(DatabaseType::Kusto.trivial_query(), "print 1");
        assert_eq!(
            DatabaseType::AnalysisServices.trivial_query(),
            "EVALUATE { 1 }"
        );
        assert_eq!(DatabaseType::Redis.trivial_query(), "PING");
        assert_eq!(DatabaseType::Oracle.trivial_query(), "SELECT 1 FROM DUAL");
        assert_eq!(DatabaseType::Postgres.trivial_query(), "SELECT 1");
    }

    #[test]
    fn kusto_identifiers_use_the_kql_escaper() {
        let quote = |s: &str| DatabaseType::Kusto.quote_identifier(s);
        assert_eq!(quote("Events"), "['Events']");
        assert_eq!(quote("it's\\x"), "['it\\'s\\\\x']");
        // A line break or separator in a name never breaks the literal.
        assert_eq!(quote("a\nb"), "['a\\nb']");
        assert_eq!(quote("a\u{2028}b"), "['a\\u2028b']");
        assert_eq!(
            quote("we ird"),
            crate::kql::json_path::quote_identifier("we ird")
        );
    }
}
