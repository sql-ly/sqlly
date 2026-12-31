//! Which Microsoft Fabric SQL item a connection talks to.
//!
//! The host name alone cannot tell a warehouse from a lakehouse SQL analytics
//! endpoint: both answer on `*.datawarehouse.fabric.microsoft.com`. The host
//! gives a first guess and [`SURFACE_PROBE_SQL`] settles it. Only a settled
//! read-only item ever stops a write.

use super::FabricSqlMode;

/// A Fabric item reached over TDS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FabricSurface {
    Warehouse,
    /// SQL analytics endpoint of a lakehouse or mirrored database.
    SqlAnalyticsEndpoint,
    /// Read-only, point-in-time view of a warehouse.
    WarehouseSnapshot,
    /// SQL database in Fabric: the Azure SQL engine, without warehouse limits.
    SqlDatabase,
}

impl FabricSurface {
    /// Whether the Fabric Data Warehouse T-SQL limits apply.
    pub fn has_warehouse_limits(self) -> bool {
        self != Self::SqlDatabase
    }

    /// Whether tables of the item itself can never be written over T-SQL.
    pub fn is_read_only(self) -> bool {
        matches!(self, Self::SqlAnalyticsEndpoint | Self::WarehouseSnapshot)
    }
}

/// What is known about a Fabric connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FabricContext {
    pub surface: FabricSurface,
    /// The server confirmed the surface; a guess from the host or the
    /// connection name may warn but never blocks.
    pub confirmed: bool,
    /// The database's default collation, when the server reported it.
    pub collation: Option<String>,
}

impl FabricContext {
    pub fn guess(surface: FabricSurface) -> Self {
        Self {
            surface,
            confirmed: false,
            collation: None,
        }
    }

    /// Whether names and text compare case-sensitively. Fabric's default,
    /// `Latin1_General_100_BIN2_UTF8`, does; the `_CI_` alternative does not.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/collation>
    pub fn is_case_sensitive(&self) -> bool {
        self.collation.as_deref().is_some_and(|name| {
            let name = name.to_ascii_uppercase();
            name.contains("_BIN") || name.contains("_CS_") || name.ends_with("_CS")
        })
    }
}

impl From<FabricSqlMode> for FabricContext {
    fn from(mode: FabricSqlMode) -> Self {
        // The caller named the target, so there is nothing to guess.
        Self {
            surface: match mode {
                FabricSqlMode::Warehouse => FabricSurface::Warehouse,
                FabricSqlMode::SqlAnalyticsEndpoint => FabricSurface::SqlAnalyticsEndpoint,
                FabricSqlMode::WarehouseSnapshot => FabricSurface::WarehouseSnapshot,
                FabricSqlMode::SqlDatabase => FabricSurface::SqlDatabase,
            },
            confirmed: true,
            collation: None,
        }
    }
}

/// The bare lower-case host of a server string (`tcp:Host.,1433` → `host`).
fn host_of(server: &str) -> String {
    let raw = server.trim();
    let raw = match raw.get(..4) {
        Some(prefix) if prefix.eq_ignore_ascii_case("tcp:") => &raw[4..],
        _ => raw,
    };
    raw.split([',', ':'])
        .next()
        .unwrap_or_default()
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

/// First guess from the host. `None` means the host is not a Fabric one.
///
/// Hosts: <https://learn.microsoft.com/en-us/fabric/data-warehouse/connectivity>
/// and <https://learn.microsoft.com/en-us/fabric/database/sql/connect>.
pub fn surface_for_host(server: &str) -> Option<FabricContext> {
    let host = host_of(server);
    if host.ends_with(".database.fabric.microsoft.com") {
        return Some(FabricContext {
            surface: FabricSurface::SqlDatabase,
            confirmed: true,
            collation: None,
        });
    }
    if host.ends_with(".sql.fabric.microsoft.com") {
        return Some(FabricContext::guess(FabricSurface::SqlAnalyticsEndpoint));
    }
    [
        ".datawarehouse.fabric.microsoft.com",
        ".datawarehouse.pbidedicated.windows.net",
    ]
    .iter()
    .any(|suffix| host.ends_with(suffix))
    .then(|| FabricContext::guess(FabricSurface::Warehouse))
}

/// Whether a server may be a SQL database in Fabric reached over its Azure
/// SQL host name, which only the engine edition can tell.
pub fn may_be_fabric_database(server: &str) -> bool {
    host_of(server).ends_with(".database.windows.net")
}

/// One row, four columns: engine edition, database edition, collation and
/// whether the database is a snapshot. Every value is cast because the
/// property functions return `sql_variant`.
///
/// Engine editions: <https://learn.microsoft.com/en-us/sql/t-sql/functions/serverproperty-transact-sql>.
/// Snapshots: <https://learn.microsoft.com/en-us/fabric/data-warehouse/create-manage-warehouse-snapshot>.
pub const SURFACE_PROBE_SQL: &str = "SELECT CAST(SERVERPROPERTY('EngineEdition') AS int) AS engine_edition, \
CAST(DATABASEPROPERTYEX(DB_NAME(), 'Edition') AS varchar(128)) AS database_edition, \
CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS varchar(128)) AS collation_name, \
CASE WHEN source_database_id IS NULL THEN 0 ELSE 1 END AS is_snapshot \
FROM sys.databases WHERE name = DB_NAME()";

/// The probe's row, as read by the caller.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SurfaceProbe {
    pub engine_edition: Option<i64>,
    pub database_edition: Option<String>,
    pub collation: Option<String>,
    pub is_snapshot: bool,
}

/// Settle a connection's surface. `host` is the guess from
/// [`surface_for_host`]; `None` with any other engine edition than 12 means
/// plain SQL Server or Azure SQL, which gets no Fabric treatment.
pub fn resolve_surface(host: Option<FabricContext>, probe: &SurfaceProbe) -> Option<FabricContext> {
    /// `SERVERPROPERTY('EngineEdition')` of a SQL database in Fabric.
    const FABRIC_SQL_DATABASE: i64 = 12;

    let edition = probe.database_edition.as_deref().unwrap_or_default();
    let context = |surface, confirmed| FabricContext {
        surface,
        confirmed,
        collation: probe.collation.clone().filter(|c| !c.is_empty()),
    };
    if probe.engine_edition == Some(FABRIC_SQL_DATABASE)
        || edition.eq_ignore_ascii_case("FabricSQLDB")
    {
        return Some(context(FabricSurface::SqlDatabase, true));
    }
    let host = host?;
    if host.surface == FabricSurface::SqlDatabase {
        return Some(context(FabricSurface::SqlDatabase, true));
    }
    if probe.is_snapshot {
        return Some(context(FabricSurface::WarehouseSnapshot, true));
    }
    // The two edition names are not in Microsoft's reference; anything else
    // keeps the unconfirmed guess, so an unknown name never blocks a write.
    if edition.eq_ignore_ascii_case("LakeWarehouse") {
        return Some(context(FabricSurface::SqlAnalyticsEndpoint, true));
    }
    if edition.eq_ignore_ascii_case("DataWarehouse") {
        return Some(context(FabricSurface::Warehouse, true));
    }
    Some(context(host.surface, false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(edition: &str) -> SurfaceProbe {
        SurfaceProbe {
            engine_edition: Some(11),
            database_edition: Some(edition.into()),
            collation: Some("Latin1_General_100_BIN2_UTF8".into()),
            is_snapshot: false,
        }
    }

    #[test]
    fn hosts_give_a_guess_and_plain_servers_none() {
        let warehouse = surface_for_host("tcp:Abc.DataWarehouse.fabric.microsoft.com,1433");
        assert_eq!(
            warehouse,
            Some(FabricContext::guess(FabricSurface::Warehouse))
        );
        let database = surface_for_host("abc.database.fabric.microsoft.com,1433").unwrap();
        assert_eq!(database.surface, FabricSurface::SqlDatabase);
        assert!(database.confirmed);
        for plain in [
            "prod.database.windows.net",
            "sql01,1433",
            "",
            "é",
            "ws-ondemand.sql.azuresynapse.net",
        ] {
            assert_eq!(surface_for_host(plain), None, "{plain}");
        }
        assert!(may_be_fabric_database("prod.database.windows.net"));
        assert!(!may_be_fabric_database("sql01"));
    }

    #[test]
    fn the_probe_settles_the_surface() {
        let host = surface_for_host("a.datawarehouse.fabric.microsoft.com");
        let surface = |p: &SurfaceProbe| {
            let c = resolve_surface(host.clone(), p).unwrap();
            (c.surface, c.confirmed)
        };
        assert_eq!(
            surface(&probe("DataWarehouse")),
            (FabricSurface::Warehouse, true)
        );
        assert_eq!(
            surface(&probe("LakeWarehouse")),
            (FabricSurface::SqlAnalyticsEndpoint, true)
        );
        // An edition name nobody has seen must not block writes.
        assert_eq!(
            surface(&probe("SomethingNew")),
            (FabricSurface::Warehouse, false)
        );
        let mut snapshot = probe("DataWarehouse");
        snapshot.is_snapshot = true;
        assert_eq!(surface(&snapshot), (FabricSurface::WarehouseSnapshot, true));
    }

    #[test]
    fn azure_sql_is_never_treated_as_fabric() {
        let mut azure = probe("GeneralPurpose");
        azure.engine_edition = Some(5);
        assert_eq!(resolve_surface(None, &azure), None);
        // Synapse serverless shares engine edition 11 with Fabric.
        assert_eq!(resolve_surface(None, &probe("LakeWarehouse")), None);
        let mut fabric = probe("FabricSQLDB");
        fabric.engine_edition = Some(12);
        let found = resolve_surface(None, &fabric).unwrap();
        assert_eq!(found.surface, FabricSurface::SqlDatabase);
        assert!(!found.surface.has_warehouse_limits());
    }

    #[test]
    fn case_sensitivity_follows_the_collation() {
        let mut context = FabricContext::guess(FabricSurface::Warehouse);
        assert!(
            !context.is_case_sensitive(),
            "unknown collation says nothing"
        );
        context.collation = Some("Latin1_General_100_BIN2_UTF8".into());
        assert!(context.is_case_sensitive());
        context.collation = Some("Latin1_General_100_CI_AS_KS_WS_SC_UTF8".into());
        assert!(!context.is_case_sensitive());
    }
}
