//! What an item stores: live files, soft-deleted files that are still
//! billed, and the split over storage tiers, from one listing of the item.
//!
//! - <https://learn.microsoft.com/en-us/fabric/onelake/how-to-get-item-size>
//! - <https://learn.microsoft.com/en-us/fabric/onelake/soft-delete>
//! - <https://learn.microsoft.com/en-us/fabric/mirroring/overview>

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::Serialize;

use super::blob::{BlobClient, BlobEntry};
use super::tiers::{StoragePrices, Tier, TierUse};
use crate::model::{FactSource, ItemType, ResourceKey};
use crate::onelake::OneLakeTransport;
use crate::rest::ApiError;

pub const DOCS_ITEM_SIZE: &str =
    "https://learn.microsoft.com/en-us/fabric/onelake/how-to-get-item-size";
pub const DOCS_SOFT_DELETE: &str = "https://learn.microsoft.com/en-us/fabric/onelake/soft-delete";

/// Pages read before a measurement stops: a million files.
pub const DEFAULT_MAX_PAGES: usize = 200;

/// How the bytes of an item are billed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Billing {
    /// Every live and soft-deleted byte.
    AllBytes,
    /// Mirrored data: free up to 1 TB for each capacity unit, counted over
    /// the whole capacity, so one item's share cannot be told on its own.
    FreeAllowance,
    /// "For native mirrored storage, OneLake storage isn't billed as it's
    /// included in the cost of items like \[...\] SQL database in Fabric":
    /// <https://learn.microsoft.com/en-us/fabric/onelake/onelake-consumption>
    NotBilled,
}

impl Billing {
    pub fn of(item_type: &ItemType) -> Self {
        match item_type {
            ItemType::MirroredDatabase => Self::FreeAllowance,
            ItemType::SqlDatabase => Self::NotBilled,
            _ => Self::AllBytes,
        }
    }
}

/// Free mirroring storage of a capacity in TB, from its SKU (`F64` is 64).
pub fn free_mirroring_tb(sku: &str) -> Option<u32> {
    sku.trim()
        .strip_prefix(['F', 'f'])
        .and_then(|n| n.parse().ok())
        .filter(|n| *n > 0)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct FolderUse {
    /// `Tables/dbo/orders`, `Files/raw`, or a top folder.
    pub folder: String,
    pub live_files: u64,
    pub live_bytes: u64,
    pub deleted_files: u64,
    pub deleted_bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct StorageReport {
    #[serde(skip)]
    pub item: ResourceKey,
    pub billing: Billing,
    /// Largest first, by live plus deleted bytes.
    pub folders: Vec<FolderUse>,
    pub live_files: u64,
    pub live_bytes: u64,
    /// `None` when the service would not list deleted files.
    pub deleted_files: Option<u64>,
    pub deleted_bytes: Option<u64>,
    /// Soft-deleted folders. What they held cannot be listed, so their bytes
    /// are missing from the totals.
    pub deleted_folders: u64,
    /// Live files per tier.
    pub tiers: BTreeMap<Tier, TierUse>,
    /// Live files whose tier the service did not name, or named in a way
    /// this version does not know.
    pub unknown_tier: TierUse,
    /// Live files that take the workspace's default tier.
    pub default_tier_files: u64,
    /// Files seen under a shortcut. They are stored, and billed, elsewhere.
    pub shortcut_files: u64,
    pub shortcut_bytes: u64,
    /// The item's shortcuts were known while adding up.
    pub shortcuts_known: bool,
    pub entries_read: u64,
    /// The whole item was listed. When false every total is a lower bound.
    pub complete: bool,
    /// Why the listing stopped early, when it was an error.
    #[serde(skip)]
    pub stopped: Option<ApiError>,
    pub read_at: DateTime<Utc>,
    #[serde(skip)]
    pub source: FactSource,
}

impl StorageReport {
    /// Bytes on the bill: live and soft-deleted. `None` when that depends on
    /// the capacity's free allowance or the deleted bytes are unknown.
    pub fn billed_bytes(&self) -> Option<u64> {
        match self.billing {
            Billing::AllBytes => Some(self.live_bytes + self.deleted_bytes?),
            Billing::FreeAllowance => None,
            Billing::NotBilled => Some(0),
        }
    }

    /// Estimated storage money per month. Soft-deleted bytes and files with
    /// no known tier are taken at the hot price. `None` as
    /// [`Self::billed_bytes`].
    pub fn monthly_cost(&self, prices: &StoragePrices) -> Option<f64> {
        if self.billed_bytes()? == 0 {
            return Some(0.0);
        }
        let tiers: f64 = self
            .tiers
            .iter()
            .map(|(tier, u)| prices.monthly(*tier, u.bytes))
            .sum();
        let hot = self.unknown_tier.bytes + self.deleted_bytes.unwrap_or(0);
        Some(tiers + prices.monthly(Tier::Hot, hot))
    }

    /// Nothing is missing from the totals that this kind of listing can
    /// show.
    pub fn is_lower_bound(&self) -> bool {
        !self.complete || self.deleted_folders > 0 || self.deleted_bytes.is_none()
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Sums {
    live_files: u64,
    live_bytes: u64,
    deleted_files: u64,
    deleted_bytes: u64,
}

/// Adds entries up as pages arrive, so the files themselves are not kept.
#[derive(Debug, Default)]
pub struct Tally {
    shortcuts: Option<Vec<String>>,
    /// Sums per folder, three levels deep.
    folders: BTreeMap<String, Sums>,
    /// Folders that hold a `_delta_log`.
    tables: BTreeSet<String>,
    totals: Sums,
    deleted_folders: u64,
    tiers: BTreeMap<Tier, TierUse>,
    unknown_tier: TierUse,
    default_tier_files: u64,
    shortcut_files: u64,
    shortcut_bytes: u64,
    entries: u64,
}

fn is_under(path: &str, folder: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

fn first_levels(path: &str, levels: usize) -> String {
    let mut parts: Vec<&str> = path.split('/').collect();
    // The last part is the file.
    parts.pop();
    parts.truncate(levels);
    parts.join("/")
}

impl Tally {
    /// `shortcuts` are full paths inside the item (`Tables/dbo/orders`);
    /// `None` when they could not be read.
    pub fn new(shortcuts: Option<Vec<String>>) -> Self {
        Self {
            shortcuts: shortcuts.map(|l| {
                l.into_iter()
                    .map(|p| p.trim_matches('/').to_string())
                    .filter(|p| !p.is_empty())
                    .collect()
            }),
            ..Self::default()
        }
    }

    pub fn add(&mut self, entry: &BlobEntry) {
        self.entries += 1;
        if entry.is_dir {
            self.deleted_folders += u64::from(entry.deleted);
            return;
        }
        let through_shortcut = self
            .shortcuts
            .iter()
            .flatten()
            .any(|s| is_under(&entry.path, s));
        if through_shortcut {
            self.shortcut_files += 1;
            self.shortcut_bytes += entry.size;
            return;
        }
        if let Some((table, _)) = entry.path.split_once("/_delta_log/") {
            self.tables.insert(table.to_string());
        }
        let folder = self
            .folders
            .entry(first_levels(&entry.path, 3))
            .or_default();
        for sums in [folder, &mut self.totals] {
            if entry.deleted {
                sums.deleted_files += 1;
                sums.deleted_bytes += entry.size;
            } else {
                sums.live_files += 1;
                sums.live_bytes += entry.size;
            }
        }
        if entry.deleted {
            return;
        }
        self.default_tier_files += u64::from(entry.tier_inferred);
        match entry.tier.as_deref().and_then(Tier::from_api) {
            Some(tier) => self.tiers.entry(tier).or_default().add(entry.size),
            None => self.unknown_tier.add(entry.size),
        }
    }

    /// The row a folder is shown under: a table by its own folder, `Files`
    /// by its first subfolder.
    fn row_of(&self, folder: &str) -> String {
        let mut levels = folder.match_indices('/').map(|(i, _)| i);
        let two = match (levels.next(), levels.next()) {
            (Some(_), Some(second)) => &folder[..second],
            _ => folder,
        };
        let in_tables = is_under(folder, "Tables");
        // `Tables/orders/date=1` belongs to `Tables/orders`;
        // `Tables/dbo/orders` is a table of its own.
        if in_tables && !self.tables.contains(two) {
            folder.to_string()
        } else {
            two.to_string()
        }
    }

    pub fn finish(self, end: TallyEnd) -> StorageReport {
        let mut rows: BTreeMap<String, Sums> = BTreeMap::new();
        for (folder, sums) in &self.folders {
            let row = rows.entry(self.row_of(folder)).or_default();
            row.live_files += sums.live_files;
            row.live_bytes += sums.live_bytes;
            row.deleted_files += sums.deleted_files;
            row.deleted_bytes += sums.deleted_bytes;
        }
        let mut folders: Vec<FolderUse> = rows
            .into_iter()
            .map(|(folder, s)| FolderUse {
                folder,
                live_files: s.live_files,
                live_bytes: s.live_bytes,
                deleted_files: s.deleted_files,
                deleted_bytes: s.deleted_bytes,
            })
            .collect();
        folders.sort_by_key(|f| std::cmp::Reverse(f.live_bytes + f.deleted_bytes));
        StorageReport {
            item: end.item,
            billing: end.billing,
            folders,
            live_files: self.totals.live_files,
            live_bytes: self.totals.live_bytes,
            deleted_files: end.deleted_listed.then_some(self.totals.deleted_files),
            deleted_bytes: end.deleted_listed.then_some(self.totals.deleted_bytes),
            deleted_folders: self.deleted_folders,
            tiers: self.tiers,
            unknown_tier: self.unknown_tier,
            default_tier_files: self.default_tier_files,
            shortcut_files: self.shortcut_files,
            shortcut_bytes: self.shortcut_bytes,
            shortcuts_known: self.shortcuts.is_some(),
            entries_read: self.entries,
            complete: end.complete,
            stopped: end.stopped,
            read_at: end.read_at,
            source: end.source,
        }
    }
}

/// How a measurement ended.
#[derive(Clone, Debug)]
pub struct TallyEnd {
    pub item: ResourceKey,
    pub billing: Billing,
    /// The listing included soft-deleted files.
    pub deleted_listed: bool,
    pub complete: bool,
    pub stopped: Option<ApiError>,
    pub read_at: DateTime<Utc>,
    pub source: FactSource,
}

/// Lists the whole item, up to `max_pages` pages of 5,000 entries. Each page
/// costs the capacity one listing transaction. `on_page` gets the number of
/// entries read so far. An error on the first page is returned; one after
/// that ends the measurement with what was added up.
pub async fn measure_storage<T: OneLakeTransport + ?Sized>(
    client: &BlobClient<'_, T>,
    billing: Billing,
    shortcuts: Option<Vec<String>>,
    max_pages: usize,
    now: DateTime<Utc>,
    mut on_page: impl FnMut(u64),
) -> Result<StorageReport, ApiError> {
    let mut tally = Tally::new(shortcuts);
    let mut deleted_listed = true;
    let mut page = match client.page(true, None).await {
        Ok(page) => page,
        // A service that does not know `include=deleted` answers 400. The
        // live files are still worth having, without a zero for the rest.
        Err(ApiError::Http { status: 400, .. } | ApiError::Unsupported { .. }) => {
            deleted_listed = false;
            client.page(false, None).await?
        }
        Err(e) => return Err(e),
    };
    let mut pages = 1;
    let mut stopped = None;
    let complete = loop {
        page.entries.iter().for_each(|e| tally.add(e));
        on_page(tally.entries);
        let Some(marker) = page.next_marker.take() else {
            break true;
        };
        if pages >= max_pages.max(1) {
            break false;
        }
        match client.page(deleted_listed, Some(&marker)).await {
            // The same marker again would list the same files twice.
            Ok(next) if next.next_marker.as_deref() == Some(marker.as_str()) => break false,
            Ok(next) => page = next,
            Err(e) => {
                stopped = Some(e);
                break false;
            }
        }
        pages += 1;
    };
    Ok(tally.finish(TallyEnd {
        item: client.item.clone(),
        billing,
        deleted_listed,
        complete,
        stopped,
        read_at: now,
        source: FactSource::OneLake,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::testing::{FakeStorage, ok, with_status};
    use super::*;
    use crate::test_support::run;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_790_000_000, 0).unwrap()
    }

    fn file(path: &str, size: u64, tier: &str, deleted: bool) -> BlobEntry {
        BlobEntry {
            path: path.into(),
            size,
            tier: Some(tier.into()),
            deleted,
            ..Default::default()
        }
    }

    fn end(billing: Billing) -> TallyEnd {
        TallyEnd {
            item: ResourceKey {
                workspace_id: "w".into(),
                item_id: "i".into(),
            },
            billing,
            deleted_listed: true,
            complete: true,
            stopped: None,
            read_at: now(),
            source: FactSource::OneLake,
        }
    }

    #[test]
    fn live_deleted_and_shortcut_bytes_are_kept_apart() {
        let mut t = Tally::new(Some(vec!["/Tables/shared".into()]));
        for f in [
            file("Tables/orders/_delta_log/0.json", 1, "Hot", false),
            file("Tables/orders/date=1/a.parquet", 100, "Hot", false),
            file("Tables/orders/b.parquet", 40, "Hot", true),
            file("Tables/dbo/items/_delta_log/0.json", 2, "Hot", false),
            file("Tables/dbo/items/c.parquet", 300, "Cold", false),
            file("Tables/shared/x.parquet", 9_999, "Hot", false),
            file("Tables/shared2/y.parquet", 5, "Hot", false),
            file("Files/raw/2026/d.csv", 7, "Archive", false),
        ] {
            t.add(&f);
        }
        t.add(&BlobEntry {
            path: "Files/gone".into(),
            is_dir: true,
            deleted: true,
            ..Default::default()
        });
        let r = t.finish(end(Billing::AllBytes));
        assert_eq!((r.live_bytes, r.deleted_bytes), (415, Some(40)));
        assert_eq!(r.billed_bytes(), Some(455));
        assert_eq!((r.shortcut_files, r.shortcut_bytes), (1, 9_999));
        let names: Vec<&str> = r.folders.iter().map(|f| f.folder.as_str()).collect();
        assert_eq!(
            names,
            [
                "Tables/dbo/items",
                "Tables/orders",
                "Files/raw",
                "Tables/shared2"
            ]
        );
        assert_eq!(r.tiers[&Tier::Cold].bytes, 300);
        assert_eq!(r.unknown_tier.bytes, 7);
        assert!(
            r.is_lower_bound(),
            "a deleted folder's files are not listed"
        );
    }

    #[test]
    fn a_mirror_s_bill_depends_on_the_capacity() {
        let mut t = Tally::new(None);
        t.add(&file("Tables/dbo/a/x.parquet", 10, "Hot", false));
        let r = t.finish(end(Billing::FreeAllowance));
        assert_eq!(r.billed_bytes(), None);
        assert_eq!(r.monthly_cost(&StoragePrices::default()), None);
        assert!(!r.shortcuts_known);
        assert_eq!(free_mirroring_tb("F64"), Some(64));
        assert_eq!(free_mirroring_tb("P1"), None);
        assert_eq!(free_mirroring_tb("FT1"), None);
    }

    #[test]
    fn a_sql_database_s_copy_in_onelake_costs_nothing() {
        let billing = Billing::of(&ItemType::SqlDatabase);
        assert_eq!(billing, Billing::NotBilled);
        let mut t = Tally::new(None);
        t.add(&file("Tables/dbo/a/x.parquet", 1 << 30, "Hot", false));
        let r = t.finish(end(billing));
        assert_eq!(r.live_bytes, 1 << 30);
        assert_eq!(r.billed_bytes(), Some(0));
        assert_eq!(r.monthly_cost(&StoragePrices::default()), Some(0.0));
    }

    #[test]
    fn cost_uses_each_tier_s_price_and_hot_for_deleted_files() {
        let gb = 1u64 << 30;
        let mut t = Tally::new(None);
        t.add(&file("Files/a", gb, "Cold", false));
        t.add(&file("Files/b", gb, "Cold", true));
        let cost = t
            .finish(end(Billing::AllBytes))
            .monthly_cost(&StoragePrices::default())
            .unwrap();
        assert!((cost - (0.004 + 0.023)).abs() < 1e-9);
    }

    fn page(name: &str, marker: &str) -> String {
        format!(
            "<EnumerationResults><Blobs><Blob><Name>i/{name}</Name><Properties><Content-Length>10</Content-Length></Properties></Blob></Blobs><NextMarker>{marker}</NextMarker></EnumerationResults>"
        )
    }

    fn measure(
        replies: Vec<Result<crate::onelake::BinaryReply, String>>,
        max_pages: usize,
    ) -> Result<StorageReport, ApiError> {
        let t = FakeStorage::new(replies);
        let client = BlobClient::new(&t, "tok", end(Billing::AllBytes).item);
        run(measure_storage(
            &client,
            Billing::AllBytes,
            None,
            max_pages,
            now(),
            |_| {},
        ))
    }

    #[test]
    fn a_listing_cut_short_says_so() {
        let full = measure(vec![ok(&page("a", "m")), ok(&page("b", ""))], 10).unwrap();
        assert!(full.complete);
        assert_eq!(full.live_bytes, 20);
        let limited = measure(vec![ok(&page("a", "m"))], 1).unwrap();
        assert!(!limited.complete && limited.is_lower_bound());
        let failed = measure(vec![ok(&page("a", "m")), Err("gone".into())], 10).unwrap();
        assert!(!failed.complete);
        assert!(matches!(failed.stopped, Some(ApiError::Transport(_))));
        assert!(measure(vec![Err("down".into())], 10).is_err());
    }

    #[test]
    fn deleted_bytes_are_unknown_rather_than_zero_when_they_cannot_be_listed() {
        let r = measure(vec![with_status(400, &[], ""), ok(&page("a", ""))], 10).unwrap();
        assert_eq!(r.deleted_bytes, None);
        assert_eq!(r.billed_bytes(), None);
        assert!(r.is_lower_bound());
    }
}
