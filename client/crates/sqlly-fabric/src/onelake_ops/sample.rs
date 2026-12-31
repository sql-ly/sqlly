//! The sample tenant's OneLake data: mirrors in each state worth showing,
//! a folder too long for one page, deleted files, tiers and shortcuts.

use chrono::{DateTime, TimeDelta, Utc};

use super::blob::BlobEntry;
use super::browse::{FolderPage, page_of};
use super::mirror_limits::CHECK_COLUMNS;
use super::mirroring::{
    MirrorError, MirrorReading, MirrorReport, MirrorState, MirrorStatus, MirrorTable, assess,
};
use super::retention::MirrorSettings;
use super::shortcuts::{ReadOutcome, ReadTest, ShortcutInfo, parse_shortcut_infos};
use super::storage::{Billing, StorageReport, Tally, TallyEnd};
use super::tables_api::{DeltaDetails, IcebergDetails, IcebergSnapshot, TableColumn, TableRef};
use super::tiers::{LifecycleRule, OneLakeSettings, RuleClock, Tier};
use crate::delta_log::{LogEntry, MemoryLogStore};
use crate::model::{FactSource, Item, ItemType, ResourceKey};
use crate::rest::{ApiError, Listing};
use crate::sample::{
    DEV_BRONZE, DEV_GOLD, DEV_SILVER, WS_DEV, WS_FINANCE, WS_PROD, sample_lakehouse_store,
};
use crate::sample_delta::LogBuilder;

const MIRROR_SALES: &str = "7c6d5e4f-0301-4b2a-9d8e-1f2a3b4c5d01";
const MIRROR_STOCK: &str = "7c6d5e4f-0302-4b2a-9d8e-1f2a3b4c5d02";
const MIRROR_LEDGER: &str = "7c6d5e4f-0303-4b2a-9d8e-1f2a3b4c5d03";
const MB: u64 = 1024 * 1024;

fn key(ws: &str, id: &str) -> ResourceKey {
    ResourceKey {
        workspace_id: ws.into(),
        item_id: id.into(),
    }
}

/// Mirrored databases of the sample tenant. They are not in the sample
/// inventory, so sections that list items there do not show them.
pub fn mirrors() -> Vec<Item> {
    [
        (WS_PROD, MIRROR_SALES, "SalesMirror"),
        (WS_PROD, MIRROR_STOCK, "StockMirror"),
        (WS_FINANCE, MIRROR_LEDGER, "LedgerMirror"),
    ]
    .into_iter()
    .map(|(ws, id, name)| Item {
        key: key(ws, id),
        item_type: ItemType::MirroredDatabase,
        display_name: name.into(),
        description: None,
        folder_id: None,
    })
    .collect()
}

fn mirror_table(
    name: &str,
    status: &str,
    rows: u64,
    synced: Option<DateTime<Utc>>,
    latency: Option<u64>,
) -> MirrorTable {
    MirrorTable {
        schema: "dbo".into(),
        name: name.into(),
        status: status.into(),
        processed_rows: Some(rows),
        processed_bytes: Some(rows * 180),
        last_sync: synced,
        latency_secs: latency,
        error: None,
    }
}

/// SalesMirror says Running and stopped nine hours ago; StockMirror is well
/// except for one table; LedgerMirror stayed paused after its capacity came
/// back.
pub fn mirror_report(
    mirror: &ResourceKey,
    max_lag_secs: u64,
    now: DateTime<Utc>,
) -> Option<MirrorReport> {
    let ago = |minutes: i64| Some(now - TimeDelta::minutes(minutes));
    let (status, tables) = match mirror.item_id.as_str() {
        MIRROR_SALES => (
            MirrorStatus::Running,
            vec![
                mirror_table("Orders", "Replicating", 1_842_116, ago(551), Some(14)),
                mirror_table("OrderLines", "Replicating", 7_390_442, ago(551), Some(16)),
                mirror_table("Customers", "Replicating", 88_120, ago(556), None),
            ],
        ),
        MIRROR_STOCK => {
            let mut dropped = mirror_table("StockCounts", "Failed", 41_007, ago(2_900), None);
            dropped.error = Some(MirrorError {
                code: "SourceTableNotFound".into(),
                message: "The source table doesn't exist".into(),
            });
            (
                MirrorStatus::Running,
                vec![
                    mirror_table("Products", "Replicating", 12_480, ago(1), Some(9)),
                    mirror_table("Warehouses", "Replicating", 64, ago(4), Some(11)),
                    mirror_table("Movements", "Snapshotting", 310_000, None, None),
                    dropped,
                ],
            )
        }
        MIRROR_LEDGER => (
            MirrorStatus::Paused,
            vec![
                mirror_table("Accounts", "Replicating", 2_204, ago(3_100), Some(12)),
                mirror_table("Entries", "Replicating", 990_310, ago(3_100), Some(13)),
            ],
        ),
        _ => return None,
    };
    Some(assess(MirrorReading {
        mirror: mirror.clone(),
        state: MirrorState {
            status,
            error: None,
        },
        capacity_state: Some("Active".into()),
        tables: Listing {
            items: tables,
            complete: true,
        },
        max_lag_secs,
        read_at: now,
        source: FactSource::SampleData,
    }))
}

pub fn mirror_settings(mirror: &ResourceKey) -> Option<MirrorSettings> {
    let (source, days) = match mirror.item_id.as_str() {
        MIRROR_SALES => ("AzureSqlDatabase", None),
        MIRROR_STOCK => ("MSSQL", Some(7)),
        MIRROR_LEDGER => ("SqlServer2025", Some(1)),
        _ => return None,
    };
    Some(MirrorSettings {
        source_type: source.into(),
        retention_days: days,
        change_data_feed: None,
        default_schema: Some("dbo".into()),
        chosen_tables: None,
    })
}

/// A result of the source check script, as copied from a results grid.
pub fn source_check_result() -> String {
    let rows = [
        "database\t\t\t\tcdc\t1",
        "database\t\t\t\treplication\t0",
        "database\t\t\t\tdelayed_durability\t0",
        "database\t\t\t\ttable_count\t1212",
        "table\tdbo\tOrdersHistory\t\ttemporal_history\t1",
        "column\tdbo\tOrders\tPlacedAt\tkey_type\tdatetime2(7)",
        "column\tdbo\tOrders\tNotes\ttype\tnvarchar(max)",
        "column\tdbo\tStores\tLocation\ttype\tgeography",
        "column\tdbo\tCarts\tPayload\ttype\tjson",
    ];
    format!("{}\n{}\n", CHECK_COLUMNS.join("\t"), rows.join("\n"))
}

/// `(path, size, days since the last change)`.
fn sample_files() -> Vec<(String, u64, i64)> {
    let mut files: Vec<(String, u64, i64)> = vec![
        ("Files/reference/regions.csv".into(), 100, 210),
        ("Files/reference/README.txt".into(), 77, 210),
        ("Files/exports/orders-2026-11.json".into(), 63, 26),
        ("Files/exports/=HYPERLINK(1).csv".into(), 8, 3),
    ];
    files.extend((0..1_250).map(|n| {
        (
            format!("Files/landing/clicks/part-{n:05}.parquet"),
            3 * MB + (n % 11) * 90_000,
            n as i64 / 20,
        )
    }));
    files
}

/// The text of the sample's small files.
pub fn file_store(now: DateTime<Utc>) -> MemoryLogStore {
    let mut store = MemoryLogStore::new();
    for (path, body) in [
        (
            "Files/reference/regions.csv",
            "Region,Country,Opened\nNorth,NO,2019-04-01\nWest,IE,2020-09-15\nSouth,ES,2021-02-20\nEast,PL,2023-06-05\n",
        ),
        (
            "Files/reference/README.txt",
            "Region names used by the daily revenue report.\nOwner: the finance data team.\n",
        ),
        (
            "Files/exports/orders-2026-11.json",
            "[{\"OrderId\":1001,\"Total\":42.5},{\"OrderId\":1002,\"Total\":17.25}]\n",
        ),
        ("Files/exports/=HYPERLINK(1).csv", "A,B\n1,2\n"),
    ] {
        store.put(path, body.as_bytes().to_vec(), Some(now));
    }
    store
}

/// One page of a sample item's folder. Every sample lakehouse has the same
/// `Files`; `Tables` lists its own tables.
pub fn folder_page(
    item: &ResourceKey,
    dir: &str,
    page_size: usize,
    continuation: Option<&str>,
    now: DateTime<Utc>,
) -> Result<FolderPage, ApiError> {
    let dir = dir.trim_matches('/');
    let mut paths = sample_files();
    paths.extend(tables(item).items.iter().map(|t| {
        (
            format!("Tables/{}/_delta_log/00000000000000000000.json", t.name),
            1_200,
            60,
        )
    }));
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut entries: Vec<LogEntry> = Vec::new();
    let mut folders = std::collections::BTreeSet::new();
    for (path, size, days) in &paths {
        let Some(rest) = path.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((folder, _)) => {
                folders.insert(format!("{prefix}{folder}"));
            }
            None => entries.push(LogEntry {
                path: path.clone(),
                is_dir: false,
                size: *size,
                last_modified: Some(now - TimeDelta::days(*days)),
            }),
        }
    }
    entries.extend(folders.into_iter().map(|path| LogEntry {
        path,
        is_dir: true,
        size: 0,
        last_modified: None,
    }));
    if entries.is_empty() {
        return Err(ApiError::NotFound {
            message: "The sample has no such folder.".into(),
            request_id: None,
        });
    }
    Ok(page_of(entries, dir, page_size, continuation))
}

/// Live, cooled and soft-deleted files, one shortcut and one deleted folder.
pub fn storage(item: &Item, now: DateTime<Utc>) -> StorageReport {
    let mut tally = Tally::new(Some(vec!["Tables/shared_products".into()]));
    let mut add = |path: String, size: u64, tier: &str, inferred: bool, deleted: bool| {
        tally.add(&BlobEntry {
            path,
            size,
            tier: Some(tier.into()),
            tier_inferred: inferred,
            deleted,
            remaining_days: deleted.then_some(4),
            ..Default::default()
        });
    };
    for t in &tables(&item.key).items {
        add(
            format!("Tables/{}/_delta_log/00000000000000000000.json", t.name),
            1_200,
            "Hot",
            true,
            false,
        );
        for n in 0..24 {
            add(
                format!("Tables/{}/part-{n:05}.parquet", t.name),
                (180 + n) * MB,
                "Hot",
                true,
                false,
            );
        }
        for n in 0..60 {
            add(
                format!("Tables/{}/old-{n:05}.parquet", t.name),
                (90 + n) * MB,
                "Hot",
                true,
                true,
            );
        }
    }
    if item.item_type != ItemType::MirroredDatabase {
        for (path, size, days) in sample_files() {
            let cool = days > 30;
            add(path, size, if cool { "Cool" } else { "Hot" }, !cool, false);
        }
        add(
            "Tables/shared_products/part-0.parquet".into(),
            700 * MB,
            "Hot",
            true,
            false,
        );
    }
    tally.add(&BlobEntry {
        path: "Files/old_exports".into(),
        is_dir: true,
        deleted: true,
        ..Default::default()
    });
    tally.finish(TallyEnd {
        item: item.key.clone(),
        billing: Billing::of(&item.item_type),
        deleted_listed: true,
        complete: true,
        stopped: None,
        read_at: now,
        source: FactSource::SampleData,
    })
}

pub fn settings() -> OneLakeSettings {
    OneLakeSettings {
        default_tier: Some("Hot".into()),
        policy: Some("Active".into()),
        access_time_tracking: Some("Active".into()),
        soft_delete: Some("Enabled".into()),
        soft_delete_days: Some(7),
        immutability: Vec::new(),
    }
}

pub fn rules() -> Vec<LifecycleRule> {
    vec![LifecycleRule {
        name: "cool-old-landing-files".into(),
        enabled: true,
        moves: vec![
            (Tier::Cool, 30, RuleClock::Modified),
            (Tier::Cold, 180, RuleClock::Modified),
        ],
        back_to_hot_on_access: false,
        prefixes: vec!["GoldLakehouse.Lakehouse/Files/landing".into()],
    }]
}

pub fn shortcuts(item: &ResourceKey) -> Listing<ShortcutInfo> {
    let body = format!(
        r#"{{"value":[
        {{"path":"Tables","name":"shared_products","target":{{"type":"OneLake","oneLake":{{"workspaceId":"{WS_FINANCE}","itemId":"6f5e4d3c-0401-4c2b-8a7d-0e1f2a3b4c01","path":"Tables/products"}}}}}},
        {{"path":"Tables","name":"customers_silver","target":{{"type":"OneLake","oneLake":{{"workspaceId":"{WS_DEV}","itemId":"{DEV_SILVER}","path":"Tables/customers"}}}}}},
        {{"path":"Files","name":"partner_feed","target":{{"type":"AmazonS3","amazonS3":{{"location":"https://larkspur-partner.s3.eu-west-1.amazonaws.com","subpath":"/feed","connectionId":"3b2a1908-0501-4d3c-9b8e-7f6a5b4c3d01"}}}}}},
        {{"path":"Files","name":"group_plan","target":{{"type":"AdlsGen2"}}}}
    ]}}"#
    );
    let items = if item.item_id == DEV_GOLD {
        parse_shortcut_infos(&body)
            .map(|p| p.items)
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Listing {
        items,
        complete: true,
    }
}

/// The sample's answer to a Test read.
pub fn read_test(shortcut: &ShortcutInfo, now: DateTime<Utc>) -> ReadTest {
    let outcome = match shortcut.name.as_str() {
        "partner_feed" => ReadOutcome::Denied(ApiError::Forbidden {
            message: "The connection's identity has no read permission on the bucket.".into(),
            request_id: None,
        }),
        "group_plan" => ReadOutcome::TargetMissing(ApiError::NotFound {
            message: "The shortcut's target does not exist.".into(),
            request_id: None,
        }),
        _ => ReadOutcome::Listed { empty: false },
    };
    ReadTest { outcome, at: now }
}

type SampleTable = (&'static str, &'static [(&'static str, &'static str)]);

fn table_columns(item: &ResourceKey) -> &'static [SampleTable] {
    match item.item_id.as_str() {
        DEV_GOLD => &[
            (
                "daily_revenue",
                &[
                    ("Day", "DATE"),
                    ("Region", "STRING"),
                    ("Revenue", "DECIMAL(18,2)"),
                ],
            ),
            (
                "orders",
                &[
                    ("OrderId", "LONG"),
                    ("CustomerId", "LONG"),
                    ("Total", "DECIMAL(18,2)"),
                    ("Region", "STRING"),
                    ("OrderTs", "TIMESTAMP"),
                ],
            ),
        ],
        DEV_SILVER => &[(
            "customers",
            &[
                ("CustomerId", "LONG"),
                ("Email", "STRING"),
                ("LoyaltyTier", "INT"),
            ],
        )],
        DEV_BRONZE => &[(
            "raw_orders",
            &[
                ("OrderId", "LONG"),
                ("Payload", "STRING"),
                ("IngestedAt", "TIMESTAMP"),
            ],
        )],
        MIRROR_SALES => &[
            ("Orders", &[("OrderId", "LONG"), ("PlacedAt", "TIMESTAMP")]),
            ("Customers", &[("CustomerId", "LONG"), ("Name", "STRING")]),
        ],
        MIRROR_STOCK => &[("Products", &[("ProductId", "LONG"), ("Name", "STRING")])],
        MIRROR_LEDGER => &[(
            "Entries",
            &[("EntryId", "LONG"), ("Amount", "DECIMAL(18,2)")],
        )],
        _ => &[],
    }
}

pub fn tables(item: &ResourceKey) -> Listing<TableRef> {
    Listing {
        items: table_columns(item)
            .iter()
            .map(|(name, _)| TableRef {
                schema: "dbo".into(),
                name: (*name).to_string(),
                format: "DELTA".into(),
                location: format!(
                    "https://onelake.dfs.fabric.microsoft.com/{}/{}/Tables/{name}",
                    item.workspace_id, item.item_id
                ),
            })
            .collect(),
        complete: true,
    }
}

fn columns_of(item: &ResourceKey, table: &str) -> Option<Vec<TableColumn>> {
    let (_, columns) = table_columns(item).iter().find(|(n, _)| *n == table)?;
    Some(
        columns
            .iter()
            .map(|(name, data_type)| TableColumn {
                name: (*name).into(),
                data_type: (*data_type).into(),
                nullable: Some(true),
                is_partition: None,
            })
            .collect(),
    )
}

pub fn delta_table(
    item: &ResourceKey,
    table: &TableRef,
    now: DateTime<Utc>,
) -> Option<DeltaDetails> {
    Some(DeltaDetails {
        format: table.format.clone(),
        location: table.location.clone(),
        table_id: None,
        created: Some(now - TimeDelta::days(60)),
        updated: Some(now - TimeDelta::hours(2)),
        columns: columns_of(item, &table.name)?,
    })
}

pub fn iceberg_table(
    item: &ResourceKey,
    table: &TableRef,
    now: DateTime<Utc>,
) -> Option<IcebergDetails> {
    let mut columns = columns_of(item, &table.name)?;
    for c in &mut columns {
        c.data_type = c.data_type.to_lowercase();
    }
    Some(IcebergDetails {
        format_version: Some(2),
        table_id: None,
        location: table.location.clone(),
        metadata_location: format!("{}/metadata/v2.metadata.json", table.location),
        updated: Some(now - TimeDelta::hours(2)),
        columns,
        snapshots: vec![
            IcebergSnapshot {
                id: "6120943718825910411".into(),
                at: Some(now - TimeDelta::hours(2)),
                operation: "append".into(),
                total_records: Some(1_842_116),
                total_files: Some(24),
                total_bytes: Some(4_600 * MB),
                is_current: true,
            },
            IcebergSnapshot {
                id: "4410027731190057736".into(),
                at: Some(now - TimeDelta::days(1)),
                operation: "append".into(),
                total_records: Some(1_790_840),
                total_files: Some(23),
                total_bytes: Some(4_410 * MB),
                is_current: false,
            },
        ],
        made_from_delta: true,
    })
}

/// The Delta logs behind the Retention view, for lakehouses and mirrors.
pub fn log_store(item: &ResourceKey, now: DateTime<Utc>) -> Option<MemoryLogStore> {
    if let Some(store) = sample_lakehouse_store(now, item) {
        return Some(store);
    }
    mirror_settings(item)?;
    let mut store = MemoryLogStore::new();
    for t in tables(item).items {
        let mut log = LogBuilder::new(&format!("Tables/dbo/{}", t.name), now - TimeDelta::days(12));
        log.create(&[("Id", "long")], &[], &[], (1, 2, &[], &[]));
        for day in 1..10 {
            log.at(now - TimeDelta::days(12 - day));
            log.write("MERGE", &[(&format!("part-{day}.parquet"), 8 * MB)], &[]);
        }
        log.merge_into(&mut store);
    }
    Some(store)
}

#[cfg(test)]
mod tests {
    use super::super::mirror_limits::{Impact, MirrorSource, evaluate, parse_facts};
    use super::super::mirroring::{DEFAULT_MAX_LAG_SECS, MirrorVerdict};
    use super::*;

    #[test]
    fn the_sample_shows_each_mirror_state() {
        let now = Utc::now();
        let verdicts: Vec<_> = mirrors()
            .iter()
            .map(|m| {
                mirror_report(&m.key, DEFAULT_MAX_LAG_SECS, now)
                    .unwrap()
                    .verdict
            })
            .collect();
        assert_eq!(
            verdicts,
            [
                MirrorVerdict::RunningButStalled,
                MirrorVerdict::SomeTables,
                MirrorVerdict::Paused
            ]
        );
        for m in mirrors() {
            assert!(log_store(&m.key, now).is_some());
            assert!(mirror_settings(&m.key).is_some());
        }
    }

    #[test]
    fn sample_folders_page_and_every_listed_small_file_opens() {
        let now = Utc::now();
        let gold = key(WS_DEV, DEV_GOLD);
        let clicks = folder_page(&gold, "Files/landing/clicks", 200, None, now).unwrap();
        assert_eq!((clicks.entries.len(), clicks.next.is_some()), (200, true));
        assert!(folder_page(&gold, "Files/none", 200, None, now).is_err());
        let store = file_store(now);
        for dir in ["Files/reference", "Files/exports"] {
            for e in folder_page(&gold, dir, 200, None, now).unwrap().entries {
                let bytes = crate::test_support::run(crate::delta_log::LogStore::read(
                    &store, &e.path, None,
                ))
                .unwrap();
                assert_eq!(bytes.len() as u64, e.size, "{}", e.path);
            }
        }
    }

    #[test]
    fn sample_storage_shortcuts_and_limits_have_something_to_show() {
        let now = Utc::now();
        let gold = Item {
            key: key(WS_DEV, DEV_GOLD),
            item_type: ItemType::Lakehouse,
            display_name: "GoldLakehouse".into(),
            description: None,
            folder_id: None,
        };
        let r = storage(&gold, now);
        assert!(r.deleted_bytes.unwrap() > r.live_bytes / 4);
        assert!(r.shortcut_bytes > 0 && r.tiers.len() == 2);
        assert_eq!(shortcuts(&gold.key).items.len(), 4);
        let facts = parse_facts(&source_check_result()).unwrap();
        let limits = evaluate(MirrorSource::AzureSqlDatabase, &facts);
        assert_eq!(limits.count(Impact::BlocksDatabase), 1);
        assert_eq!(limits.count(Impact::DropsColumn), 1);
    }
}
