use async_trait::async_trait;
#[cfg(not(target_arch = "wasm32"))]
use sqlly_core::{ConnectionKind, StudioError};
use sqlly_core::{ConnectionProfile, DatabaseSummary, StudioResult};
#[cfg(not(target_arch = "wasm32"))]
use sqlly_engines::pg::SqlTransport;

/// Port: connection lifecycle and discovery.
///
/// The default impl routes each call to the native transport for the
/// profile's engine family (TDS, PostgreSQL, MySQL, SQLite), returning native
/// types (`DatabaseSummary`) with no serialization. A different frontend or a
/// remote adapter can supply its own implementation.
#[async_trait]
pub trait ConnectionManager: Send + Sync {
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()>;
    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>>;
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Default)]
pub struct DefaultConnectionManager {
    tds: sqlly_engines::tds::TiberiusTransport,
    pg: sqlly_engines::pg::PostgresTransport,
    mysql: sqlly_engines::mysql::MySqlTransport,
    sqlite: sqlly_engines::sqlite::SqliteTransport,
    libsql: sqlly_engines::libsql::LibSqlTransport,
    duckdb: sqlly_engines::duckdb::DuckDbTransport,
    lance: sqlly_engines::lance::LanceTransport,
    clickhouse: sqlly_engines::clickhouse::ClickHouseTransport,
    oracle: sqlly_engines::oracle::OracleTransport,
    redis: sqlly_engines::redis::RedisTransport,
    kusto: sqlly_engines::kusto::KustoTransport,
    docstore: crate::query::docstore::DocStoreTransport,
    semantic_model: sqlly_engines::ssas::SemanticModelTransport,
    snowflake: sqlly_engines::snowflake::SnowflakeTransport,
    bigquery: sqlly_engines::bigquery::BigQueryTransport,
    databricks: sqlly_engines::databricks::DatabricksTransport,
    redshift: sqlly_engines::redshift::RedshiftTransport,
}

#[cfg(not(target_arch = "wasm32"))]
impl DefaultConnectionManager {
    pub fn new() -> Self {
        crate::vault::install();
        Self::default()
    }

    /// The native transport for the profile's engine family, or a clear
    /// unsupported error for kinds without a native driver — mirroring the
    /// dispatch the query executor performs.
    fn transport_for(&self, profile: &ConnectionProfile) -> StudioResult<&dyn SqlTransport> {
        crate::cloud_auth::warehouse::require_driver(profile.database_type)?;
        match profile.database_type.connection_kind() {
            ConnectionKind::Tds => Ok(&self.tds),
            ConnectionKind::PostgresWire => Ok(&self.pg),
            ConnectionKind::MySqlWire => Ok(&self.mysql),
            ConnectionKind::SqliteFile => Ok(&self.sqlite),
            ConnectionKind::HranaHttp => Ok(&self.libsql),
            ConnectionKind::DuckDbFile => Ok(&self.duckdb),
            ConnectionKind::LanceLocal => Ok(&self.lance),
            ConnectionKind::ClickHouseHttp => Ok(&self.clickhouse),
            ConnectionKind::OracleNet => Ok(&self.oracle),
            ConnectionKind::Resp => Ok(&self.redis),
            ConnectionKind::KustoHttp => Ok(&self.kusto),
            ConnectionKind::DocStore => Ok(&self.docstore),
            ConnectionKind::AnalysisServicesHttp => Ok(&self.semantic_model),
            ConnectionKind::SnowflakeHttp => Ok(&self.snowflake),
            ConnectionKind::BigQueryHttp => Ok(&self.bigquery),
            ConnectionKind::DatabricksHttp => Ok(&self.databricks),
            ConnectionKind::RedshiftWire => Ok(&self.redshift),
            other => Err(StudioError::CapabilityNotSupported(format!(
                "no driver yet for {} ({other:?} connections)",
                profile.database_type.display_name()
            ))),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[async_trait]
impl ConnectionManager for DefaultConnectionManager {
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        let transport = self.transport_for(profile)?;
        let ready = crate::cloud_auth::warehouse::signed_in(profile).await?;
        let outcome = transport.test_connection(&ready.profile).await;
        if let Err(error) = &outcome {
            forget_refused_redshift_iam(profile, ready.minted_here, error).await;
        }
        outcome
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        let transport = self.transport_for(profile)?;
        let ready = crate::cloud_auth::warehouse::signed_in(profile).await?;
        let outcome = transport.list_databases(&ready.profile).await;
        if let Err(error) = &outcome {
            forget_refused_redshift_iam(profile, ready.minted_here, error).await;
        }
        outcome
    }
}

#[cfg(not(target_arch = "wasm32"))]
async fn forget_refused_redshift_iam(
    profile: &ConnectionProfile,
    minted_here: bool,
    error: &StudioError,
) {
    if profile.database_type == sqlly_core::DatabaseType::Redshift
        && minted_here
        && matches!(
            error,
            StudioError::Authentication(_) | StudioError::AuthenticationMessage(_)
        )
    {
        crate::cloud_auth::redshift::forget_credentials(profile).await;
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use sqlly_core::{DatabaseType, SecretProvider, SecretRef};

    fn profile_for(db: DatabaseType) -> ConnectionProfile {
        let mut p = ConnectionProfile::sql_login(
            "t",
            ":memory:",
            "u",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        p.database_type = db;
        p
    }

    #[tokio::test]
    async fn sqlite_profiles_route_to_the_sqlite_driver() {
        // SQLite is in-process, so a real end-to-end proof needs no server:
        // an in-memory profile tests fine and lists its `main` database. On
        // the pre-dispatch code this attempted a TDS handshake against the
        // file path and failed.
        let manager = DefaultConnectionManager::new();
        let profile = profile_for(DatabaseType::Sqlite);
        manager.test_connection(&profile).await.unwrap();
        let dbs = manager.list_databases(&profile).await.unwrap();
        assert!(!dbs.is_empty());
    }

    /// Most per-engine choices end in a `_` arm that compiles for a new engine
    /// and quietly gives it SQL Server's or PostgreSQL's answer. An engine
    /// offered to users must have had each of these decided.
    #[test]
    fn every_engine_with_a_driver_is_fully_wired() {
        use sqlly_core::ConnectionKind;
        use sqlly_intel::metadata::dialect::MetadataDialect;
        let manager = DefaultConnectionManager::new();
        for db in DatabaseType::ALL {
            if !db.has_native_driver() {
                continue;
            }
            let kind = db.connection_kind();
            assert!(
                manager.transport_for(&profile_for(db)).is_ok(),
                "{db:?} has no transport"
            );
            // Redis and the document stores have no SQL catalog, and the Lance
            // driver lists its own.
            if !matches!(
                kind,
                ConnectionKind::Resp | ConnectionKind::DocStore | ConnectionKind::LanceLocal
            ) {
                assert!(
                    MetadataDialect::for_database_type(db).is_some(),
                    "{db:?} has no metadata dialect"
                );
            }
            if kind != ConnectionKind::LanceLocal {
                assert!(
                    crate::server_info::probe_sql(db).is_some(),
                    "{db:?} has no server-info probe"
                );
            }
            let port = sqlly_core::credential_proxy::default_port(db);
            let file = matches!(
                kind,
                ConnectionKind::SqliteFile
                    | ConnectionKind::DuckDbFile
                    | ConnectionKind::LanceLocal
            );
            assert_eq!(port == 1433, kind == ConnectionKind::Tds, "{db:?}: {port}");
            assert_eq!(port == 0, file, "{db:?}: {port}");
            if db.is_http_warehouse() {
                assert!(
                    !sqlly_intel::query::safety::rollback_wrap_supported(db),
                    "{db:?} cannot undo a run"
                );
            }
        }
    }

    #[tokio::test]
    async fn unsupported_kinds_report_a_clear_capability_error() {
        let manager = DefaultConnectionManager::new();
        let profile = profile_for(DatabaseType::Db2);
        let err = manager.test_connection(&profile).await.unwrap_err();
        assert!(
            matches!(err, StudioError::CapabilityNotSupported(_)),
            "{err}"
        );
    }
}
