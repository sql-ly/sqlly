//! What the connected cluster reports about itself: nodes, sizes, daily
//! ingestion, and who used its CPU. Output columns:
//! learn.microsoft.com/kusto/management/show-databases, show-table-details-command,
//! show-extents and commands-and-queries; `.show cluster` from Microsoft's
//! own Kusto-Query-Language command definitions.

use super::cache::bytes;
use super::{Decimal, bytes_to_gb};
use crate::RawTable;
use crate::text::entity;

/// Whole days the ingestion average covers.
pub const INGEST_DAYS: u64 = 7;
/// Past this many extents, listing them loads the cluster; Microsoft warns
/// about millions (show-extents), this asks well before that.
pub const LARGE_EXTENT_COUNT: u64 = 1_000_000;

/// The Azure region in `<cluster>.<region>.kusto.windows.net`. A short host
/// such as `help.kusto.windows.net` names none.
pub fn region_of_host(host: &str) -> Option<String> {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let name = [".kusto.windows.net", ".kusto.usgovcloudapi.net"]
        .iter()
        .find_map(|suffix| host.strip_suffix(suffix))?;
    let (cluster, region) = name.split_once('.')?;
    let plain = !cluster.is_empty()
        && !region.is_empty()
        && region.bytes().all(|b| b.is_ascii_alphanumeric());
    plain.then(|| region.to_string())
}

/// `.show cluster`, one row a node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClusterNodes {
    pub nodes: u64,
    /// `None` when not reported, or when nodes differ.
    pub cores: Option<u64>,
}

pub fn cluster_nodes(table: &RawTable) -> Option<ClusterNodes> {
    if table.rows.is_empty() || table.truncated {
        return None;
    }
    let mut cores = (0..table.rows.len()).map(|row| table.integer(row, &["ProcessorCount"]));
    let first = cores.next().flatten();
    let same = cores.all(|c| c == first);
    Some(ClusterNodes {
        nodes: table.rows.len() as u64,
        cores: first
            .filter(|_| same)
            .and_then(|c| u64::try_from(c).ok())
            .filter(|c| *c > 0),
    })
}

/// One row of `.show cluster databases datastats`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatabaseSize {
    pub name: String,
    pub stored: Option<u64>,
    pub hot: Option<u64>,
    pub original: Option<u64>,
    pub extents: Option<u64>,
}

pub fn database_sizes(table: &RawTable) -> Vec<DatabaseSize> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some(DatabaseSize {
                name: table.text(row, &["DatabaseName"])?,
                stored: bytes(table, row, &["ExtentSize"]),
                hot: bytes(table, row, &["HotExtentSize"]),
                original: bytes(table, row, &["OriginalSize"]),
                extents: bytes(table, row, &["TotalExtents"]),
            })
        })
        .collect()
}

/// One row of `.show tables details`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableSize {
    pub name: String,
    pub stored: Option<u64>,
    pub hot: Option<u64>,
    pub caching_policy: Option<String>,
    pub retention_policy: Option<String>,
}

pub fn table_sizes(table: &RawTable) -> Vec<TableSize> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some(TableSize {
                name: table.text(row, &["TableName"])?,
                stored: bytes(table, row, &["TotalExtentSize"]),
                hot: bytes(table, row, &["HotExtentSize"]),
                caching_policy: table.text(row, &["CachingPolicy"]),
                retention_policy: table.text(row, &["RetentionPolicy"]),
            })
        })
        .collect()
}

/// Data that arrived in the last [`INGEST_DAYS`] whole days, cluster-wide.
pub fn ingestion_command() -> String {
    format!(
        ".show cluster extents\n| where MaxCreatedOn >= startofday(ago({INGEST_DAYS}d)) and MaxCreatedOn < startofday(now())\n| summarize OriginalSize = sum(OriginalSize), ExtentSize = sum(ExtentSize)"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ingestion {
    /// Uncompressed gigabytes a day.
    pub gb_per_day: Decimal,
    /// Original over stored size. `None` when nothing arrived.
    pub compression: Option<Decimal>,
}

pub fn ingestion(table: &RawTable) -> Option<Ingestion> {
    let original = bytes_to_gb(bytes(table, 0, &["OriginalSize"])?);
    let stored = bytes_to_gb(bytes(table, 0, &["ExtentSize"])?);
    Some(Ingestion {
        gb_per_day: original.over(Decimal::whole(INGEST_DAYS))?,
        compression: original.over(stored).filter(|c| !c.is_zero()),
    })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CpuBy {
    #[default]
    Application,
    User,
    Database,
    WorkloadGroup,
}

impl CpuBy {
    pub const ALL: [Self; 4] = [
        Self::Application,
        Self::User,
        Self::Database,
        Self::WorkloadGroup,
    ];

    fn column(self) -> &'static str {
        match self {
            // The service writes both `[none]` and nothing for no name.
            Self::Application => "iff(Application == '[none]', '', Application)",
            Self::User => "User",
            Self::Database => "Database",
            Self::WorkloadGroup => "WorkloadGroup",
        }
    }
}

/// CPU of finished queries and commands in the last `days` (the service
/// keeps 30). Without a monitor role the answer holds only the caller's own.
pub fn cpu_shares_command(by: CpuBy, days: u64) -> String {
    format!(
        ".show commands-and-queries\n| where StartedOn > ago({}d)\n| summarize CpuMilliseconds = tolong(sum(TotalCpu) / 1ms), Runs = count() by Name = tostring({})\n| sort by CpuMilliseconds desc",
        days.clamp(1, 30),
        by.column()
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CpuShare {
    /// Empty when the service recorded no name.
    pub name: String,
    pub cpu_ms: u64,
    pub runs: Option<i64>,
}

/// `None` when a row has no CPU figure: shares of an unknown whole would be
/// wrong for everyone.
pub fn cpu_shares(table: &RawTable) -> Option<Vec<CpuShare>> {
    (0..table.rows.len())
        .map(|row| {
            Some(CpuShare {
                name: table.text(row, &["Name"]).unwrap_or_default(),
                cpu_ms: u64::try_from(table.integer(row, &["CpuMilliseconds"])?).ok()?,
                runs: table.integer(row, &["Runs"]),
            })
        })
        .collect()
}

/// `amount` shared out by `weights`. The parts add up to `amount` exactly.
/// `None` when there is nothing to weigh by.
pub fn split(amount: Decimal, weights: &[u64]) -> Option<Vec<Decimal>> {
    let whole: i128 = weights.iter().map(|w| i128::from(*w)).sum();
    if whole == 0 {
        return None;
    }
    let mut parts = Vec::with_capacity(weights.len());
    let mut remainders = Vec::with_capacity(weights.len());
    for (i, weight) in weights.iter().enumerate() {
        let share = amount.units().checked_mul(i128::from(*weight))?;
        parts.push(share / whole);
        remainders.push((share % whole, i));
    }
    let left = amount.units() - parts.iter().sum::<i128>();
    remainders.sort_unstable_by(|a, b| b.cmp(a));
    for (_, i) in remainders.iter().take(usize::try_from(left).ok()?) {
        parts[*i] += 1;
    }
    Some(parts.into_iter().map(Decimal::from_units).collect())
}

/// Quotas of a free cluster
/// (learn.microsoft.com/azure/data-explorer/start-for-free).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FreeLimits {
    pub original_gb: u64,
    pub stored_gb: u64,
    pub databases: u64,
    pub tables_per_database: u64,
    pub columns_per_table: u64,
    pub materialized_views_per_database: u64,
}

pub const FREE_LIMITS: FreeLimits = FreeLimits {
    original_gb: 100,
    stored_gb: 20,
    databases: 10,
    tables_per_database: 100,
    columns_per_table: 200,
    materialized_views_per_database: 5,
};

pub fn schema_counts_command(database: &str) -> String {
    format!(
        ".show database {} schema\n| where isnotempty(TableName)\n| summarize Columns = countif(isnotempty(ColumnName)) by TableName\n| summarize Tables = count(), WidestTable = max(Columns)",
        entity(database)
    )
}

/// Tables in the database and columns in its widest one.
pub fn schema_counts(table: &RawTable) -> Option<(u64, u64)> {
    let count = |name| {
        table
            .integer(0, &[name])
            .and_then(|n| u64::try_from(n).ok())
    };
    let tables = count("Tables")?;
    // `max` over no tables is null.
    let widest = count("WidestTable").or((tables == 0).then_some(0))?;
    Some((tables, widest))
}

#[cfg(test)]
mod tests {
    use super::super::prices::tests::d;
    use super::*;

    #[test]
    fn the_region_comes_from_the_host_or_not_at_all() {
        let region = |host| region_of_host(host);
        assert_eq!(
            region("MyCluster.WestEurope.kusto.windows.net").as_deref(),
            Some("westeurope")
        );
        for host in [
            "help.kusto.windows.net",
            "localhost",
            "x.z5.kusto.fabric.microsoft.com",
            "a.b.c.kusto.windows.net",
            "a.westus.kusto.windows.net.evil.com",
        ] {
            assert_eq!(region(host), None, "{host}");
        }
    }

    #[test]
    fn nodes_with_different_cores_have_no_single_core_count() {
        let same = RawTable::from_text(&["ProcessorCount"], &[&["8"], &["8"]]);
        assert_eq!(
            cluster_nodes(&same),
            Some(ClusterNodes {
                nodes: 2,
                cores: Some(8)
            })
        );
        let mixed = RawTable::from_text(&["ProcessorCount"], &[&["8"], &["16"]]);
        assert_eq!(cluster_nodes(&mixed).unwrap().cores, None);
        let unnamed = RawTable::from_text(&["NodeId"], &[&["a"]]);
        assert_eq!(cluster_nodes(&unnamed).unwrap().cores, None);
        assert_eq!(cluster_nodes(&RawTable::default()), None);
    }

    #[test]
    fn ingestion_is_an_average_and_nothing_stored_has_no_ratio() {
        let gib = 1_u64 << 30;
        let (original, stored) = ((70 * gib).to_string(), (7 * gib).to_string());
        let table = RawTable::from_text(&["OriginalSize", "ExtentSize"], &[&[&original, &stored]]);
        let read = ingestion(&table).unwrap();
        assert_eq!(read.gb_per_day, d("10"));
        assert_eq!(read.compression, Some(d("10")));
        let empty = RawTable::from_text(&["OriginalSize", "ExtentSize"], &[&["0", "0"]]);
        assert_eq!(ingestion(&empty).unwrap().compression, None);
        assert_eq!(ingestion(&RawTable::default()), None);
    }

    #[test]
    fn missing_sizes_stay_missing() {
        let table = RawTable::from_text(&["DatabaseName", "ExtentSize"], &[&["Db", "2048.0"]]);
        let sizes = database_sizes(&table);
        assert_eq!(sizes[0].stored, Some(2048));
        assert_eq!(sizes[0].hot, None);
        let table = RawTable::from_text(&["TableName"], &[&["it's"]]);
        assert_eq!(table_sizes(&table)[0].stored, None);
    }

    #[test]
    fn parts_add_up_to_the_whole() {
        let parts = split(d("100"), &[1, 1, 1]).unwrap();
        let sum = parts
            .iter()
            .try_fold(Decimal::ZERO, |sum, p| sum.plus(*p))
            .unwrap();
        assert_eq!(sum, d("100"));
        assert_eq!(split(d("100"), &[0, 5]).unwrap(), [d("0"), d("100")]);
        assert_eq!(split(d("100"), &[0, 0]), None);
        assert_eq!(split(d("100"), &[]), None);
    }

    #[test]
    fn an_unreadable_cpu_figure_stops_the_split() {
        let table = RawTable::from_text(
            &["Name", "CpuMilliseconds", "Runs"],
            &[&["Grafana", "900", "3"], &["", "100", "1"]],
        );
        let shares = cpu_shares(&table).unwrap();
        assert_eq!((shares[0].cpu_ms, shares[1].name.as_str()), (900, ""));
        let broken = RawTable::from_text(&["Name", "CpuMilliseconds"], &[&["a", "n/a"]]);
        assert_eq!(cpu_shares(&broken), None);
        assert!(cpu_shares_command(CpuBy::User, 400).contains("ago(30d)"));
        assert!(
            cpu_shares_command(CpuBy::Application, 7)
                .contains("by Name = tostring(iff(Application == '[none]', '', Application))\n")
        );
    }

    #[test]
    fn counts_the_schema() {
        assert!(schema_counts_command("a'b").starts_with(r".show database ['a\'b'] schema"));
        let table = RawTable::from_text(&["Tables", "WidestTable"], &[&["12", "140"]]);
        assert_eq!(schema_counts(&table), Some((12, 140)));
        let none = RawTable::from_text(&["Tables", "WidestTable"], &[&["0", ""]]);
        assert_eq!(schema_counts(&none), Some((0, 0)));
        assert_eq!(schema_counts(&RawTable::default()), None);
    }
}
