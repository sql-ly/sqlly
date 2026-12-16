//! A bounded, in-memory cache of recently fetched Data grid pages (spec
//! GRID: "clear result cache, with configurable retention and sensitive-data
//! policy"). Pure state, no GPUI.
//!
//! Nothing is written to disk. Entries live at most for the tab's session,
//! the cache holds at most [`MAX_CACHED_ROWS`] rows and an estimated
//! [`MAX_CACHED_BYTES`], and the least recently used page goes first. A page
//! whose columns include a sensitive column is never stored, and caching can
//! be turned off for a whole connection.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use sqlly_core::CellValue;

use super::super::backend::{PageRequest, TableRows};

pub(crate) const MAX_CACHED_ROWS: usize = 20_000;
pub(crate) const MAX_CACHED_BYTES: usize = 32 * 1024 * 1024;
/// Fixed per-cell overhead in the size estimate.
const CELL_OVERHEAD_BYTES: usize = 24;

/// How long a fetched page may be shown again without asking the backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CacheRetention {
    /// Nothing is kept.
    Off,
    /// Kept until the tab closes or the cache is cleared (the default).
    #[default]
    Session,
    /// Kept for five minutes after the fetch.
    FiveMinutes,
}

impl CacheRetention {
    pub const ALL: [CacheRetention; 3] = [Self::Session, Self::FiveMinutes, Self::Off];

    fn ttl(self) -> Option<Duration> {
        match self {
            Self::FiveMinutes => Some(Duration::from_secs(5 * 60)),
            Self::Off | Self::Session => None,
        }
    }

    pub fn label_key(self) -> &'static str {
        match self {
            Self::Off => "lance.data.cache_retention_off",
            Self::Session => "lance.data.cache_retention_session",
            Self::FiveMinutes => "lance.data.cache_retention_five_minutes",
        }
    }
}

/// Whether a fetched page went into the cache, and if not why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CacheStore {
    Stored,
    Disabled,
    /// The page shows at least one sensitive column (named).
    Sensitive(String),
    /// The page alone is larger than the whole budget.
    TooLarge,
}

/// A page served from the cache, with when it was fetched.
#[derive(Debug, Clone)]
pub(crate) struct CachedPage {
    pub rows: Arc<TableRows>,
    pub fetched_at: Instant,
    pub has_next: bool,
}

#[derive(Debug, Clone)]
struct Entry {
    page: CachedPage,
    bytes: usize,
}

#[derive(Debug, Default)]
pub(crate) struct PageCache {
    retention: CacheRetention,
    entries: HashMap<PageRequest, Entry>,
    /// Least recently used first.
    order: VecDeque<PageRequest>,
    rows: usize,
    bytes: usize,
    /// Columns the user marked sensitive in this tab.
    marked_sensitive: HashSet<String>,
}

impl PageCache {
    pub fn retention(&self) -> CacheRetention {
        self.retention
    }

    pub fn set_retention(&mut self, retention: CacheRetention) {
        self.retention = retention;
        if retention == CacheRetention::Off {
            self.clear();
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn cached_rows(&self) -> usize {
        self.rows
    }

    #[cfg(test)]
    pub fn cached_bytes(&self) -> usize {
        self.bytes
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.rows = 0;
        self.bytes = 0;
    }

    pub fn is_marked_sensitive(&self, column: &str) -> bool {
        self.marked_sensitive.contains(column)
    }

    /// Marks or unmarks a column as sensitive. Marking drops every cached
    /// page that shows it.
    pub fn set_marked_sensitive(&mut self, column: &str, sensitive: bool) {
        if !sensitive {
            self.marked_sensitive.remove(column);
            return;
        }
        self.marked_sensitive.insert(column.to_string());
        let doomed: Vec<PageRequest> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.page.rows.columns.iter().any(|got| got.name == column))
            .map(|(request, _)| request.clone())
            .collect();
        for request in doomed {
            self.remove(&request);
        }
    }

    /// The cached page for `request`, unless caching is off for this
    /// connection, the retention is off or the entry has expired.
    pub fn get(
        &mut self,
        request: &PageRequest,
        connection_enabled: bool,
        now: Instant,
    ) -> Option<CachedPage> {
        if !connection_enabled || self.retention == CacheRetention::Off {
            return None;
        }
        let expired = self.entries.get(request).is_some_and(|entry| {
            self.retention
                .ttl()
                .is_some_and(|ttl| now.saturating_duration_since(entry.page.fetched_at) > ttl)
        });
        if expired {
            self.remove(request);
            return None;
        }
        let page = self.entries.get(request)?.page.clone();
        self.touch(request);
        Some(page)
    }

    /// Stores a freshly fetched page (already trimmed to the page size).
    /// `sensitive` names columns the masking rules treat as sensitive.
    pub fn put(
        &mut self,
        request: PageRequest,
        page: CachedPage,
        connection_enabled: bool,
        sensitive: &dyn Fn(&str) -> bool,
    ) -> CacheStore {
        if !connection_enabled || self.retention == CacheRetention::Off {
            return CacheStore::Disabled;
        }
        if let Some(column) =
            page.rows.columns.iter().find(|column| {
                self.marked_sensitive.contains(&column.name) || sensitive(&column.name)
            })
        {
            return CacheStore::Sensitive(column.name.clone());
        }
        let rows = page.rows.rows.len();
        let bytes = estimate_bytes(&page.rows);
        if rows > MAX_CACHED_ROWS || bytes > MAX_CACHED_BYTES {
            return CacheStore::TooLarge;
        }
        self.remove(&request);
        while self.rows + rows > MAX_CACHED_ROWS || self.bytes + bytes > MAX_CACHED_BYTES {
            let Some(oldest) = self.order.front().cloned() else {
                break;
            };
            self.remove(&oldest);
        }
        self.rows += rows;
        self.bytes += bytes;
        self.order.push_back(request.clone());
        self.entries.insert(request, Entry { page, bytes });
        CacheStore::Stored
    }

    fn touch(&mut self, request: &PageRequest) {
        if let Some(position) = self.order.iter().position(|got| got == request) {
            let request = self.order.remove(position).expect("position is in range");
            self.order.push_back(request);
        }
    }

    fn remove(&mut self, request: &PageRequest) {
        if let Some(entry) = self.entries.remove(request) {
            self.rows -= entry.page.rows.rows.len();
            self.bytes -= entry.bytes;
            self.order.retain(|got| got != request);
        }
    }
}

/// A rough upper-bound size of the cell values, enough to keep memory
/// bounded; not an allocator measurement.
pub(crate) fn estimate_bytes(rows: &TableRows) -> usize {
    rows.rows
        .iter()
        .flatten()
        .map(|cell| {
            CELL_OVERHEAD_BYTES
                + match cell {
                    CellValue::String(text) => text.len(),
                    CellValue::Bytes(bytes) => bytes.len(),
                    CellValue::Null
                    | CellValue::Bool(_)
                    | CellValue::I64(_)
                    | CellValue::F64(_) => 0,
                }
        })
        .sum()
}

/// Connections whose Lance pages must not be cached, for this app session.
fn disabled_connections() -> &'static Mutex<HashSet<uuid::Uuid>> {
    static DISABLED: OnceLock<Mutex<HashSet<uuid::Uuid>>> = OnceLock::new();
    DISABLED.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn connection_cache_enabled(profile_id: uuid::Uuid) -> bool {
    !disabled_connections()
        .lock()
        .is_ok_and(|disabled| disabled.contains(&profile_id))
}

pub(crate) fn set_connection_cache_enabled(profile_id: uuid::Uuid, enabled: bool) {
    if let Ok(mut disabled) = disabled_connections().lock() {
        if enabled {
            disabled.remove(&profile_id);
        } else {
            disabled.insert(profile_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use sqlly_core::ResultColumn;

    use super::*;

    fn request(offset: usize) -> PageRequest {
        PageRequest {
            table: "chunks".into(),
            version: None,
            projection: vec!["id".into(), "text".into()],
            filter: None,
            order_by: None,
            key: None,
            offset,
            limit: 101,
        }
    }

    fn page(columns: &[&str], rows: usize, text: &str) -> CachedPage {
        CachedPage {
            rows: Arc::new(TableRows {
                columns: columns
                    .iter()
                    .map(|name| ResultColumn {
                        name: name.to_string(),
                        data_type: "Utf8".into(),
                        nullable: true,
                    })
                    .collect(),
                rows: (0..rows)
                    .map(|_| {
                        columns
                            .iter()
                            .map(|_| CellValue::String(text.into()))
                            .collect()
                    })
                    .collect(),
                resolved_version: 3,
            }),
            fetched_at: Instant::now(),
            has_next: true,
        }
    }

    fn nothing_sensitive(_: &str) -> bool {
        false
    }

    #[test]
    fn a_stored_page_is_served_again_until_cleared() {
        let mut cache = PageCache::default();
        assert_eq!(cache.retention(), CacheRetention::Session);
        let now = Instant::now();
        assert!(cache.get(&request(0), true, now).is_none());
        assert_eq!(
            cache.put(request(0), page(&["id"], 3, "a"), true, &nothing_sensitive),
            CacheStore::Stored
        );
        let hit = cache.get(&request(0), true, now).unwrap();
        assert_eq!(hit.rows.rows.len(), 3);
        assert!(hit.has_next);
        assert!(cache.get(&request(100), true, now).is_none());
        assert_eq!(cache.cached_rows(), 3);
        cache.clear();
        assert!(cache.get(&request(0), true, now).is_none());
        assert_eq!(
            (cache.len(), cache.cached_rows(), cache.cached_bytes()),
            (0, 0, 0)
        );
    }

    #[test]
    fn retention_off_or_a_disabled_connection_keeps_nothing() {
        let mut cache = PageCache::default();
        let now = Instant::now();
        cache.put(request(0), page(&["id"], 1, "a"), true, &nothing_sensitive);
        assert!(cache.get(&request(0), false, now).is_none());
        assert_eq!(
            cache.put(request(1), page(&["id"], 1, "a"), false, &nothing_sensitive),
            CacheStore::Disabled
        );
        cache.set_retention(CacheRetention::Off);
        assert_eq!(cache.len(), 0, "turning retention off clears the cache");
        assert_eq!(
            cache.put(request(0), page(&["id"], 1, "a"), true, &nothing_sensitive),
            CacheStore::Disabled
        );
    }

    #[test]
    fn timed_retention_expires_entries() {
        let mut cache = PageCache::default();
        cache.set_retention(CacheRetention::FiveMinutes);
        let fetched = page(&["id"], 1, "a");
        let at = fetched.fetched_at;
        cache.put(request(0), fetched, true, &nothing_sensitive);
        assert!(
            cache
                .get(&request(0), true, at + Duration::from_secs(60))
                .is_some()
        );
        assert!(
            cache
                .get(&request(0), true, at + Duration::from_secs(301))
                .is_none()
        );
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn sensitive_columns_are_never_cached() {
        let mut cache = PageCache::default();
        let masking = |column: &str| column == "api_token";
        assert_eq!(
            cache.put(
                request(0),
                page(&["id", "api_token"], 1, "a"),
                true,
                &masking
            ),
            CacheStore::Sensitive("api_token".into())
        );
        cache.put(request(1), page(&["id", "email"], 1, "a"), true, &masking);
        cache.put(request(2), page(&["id"], 1, "a"), true, &masking);
        cache.set_marked_sensitive("email", true);
        assert!(cache.is_marked_sensitive("email"));
        let now = Instant::now();
        assert!(
            cache.get(&request(1), true, now).is_none(),
            "marking evicts"
        );
        assert!(cache.get(&request(2), true, now).is_some());
        assert_eq!(
            cache.put(request(1), page(&["email"], 1, "a"), true, &masking),
            CacheStore::Sensitive("email".into())
        );
        cache.set_marked_sensitive("email", false);
        assert_eq!(
            cache.put(request(1), page(&["email"], 1, "a"), true, &masking),
            CacheStore::Stored
        );
    }

    #[test]
    fn the_least_recently_used_page_goes_first_when_over_budget() {
        let mut cache = PageCache::default();
        let now = Instant::now();
        let half = MAX_CACHED_ROWS / 2;
        cache.put(
            request(0),
            page(&["id"], half, ""),
            true,
            &nothing_sensitive,
        );
        cache.put(
            request(1),
            page(&["id"], half, ""),
            true,
            &nothing_sensitive,
        );
        // Touch page 0 so page 1 is the oldest.
        assert!(cache.get(&request(0), true, now).is_some());
        cache.put(request(2), page(&["id"], 10, ""), true, &nothing_sensitive);
        assert!(cache.get(&request(1), true, now).is_none());
        assert!(cache.get(&request(0), true, now).is_some());
        assert!(cache.cached_rows() <= MAX_CACHED_ROWS);

        // Byte budget: one page of large strings evicts the rest.
        let big = "x".repeat(MAX_CACHED_BYTES / 4);
        cache.put(request(3), page(&["id"], 3, &big), true, &nothing_sensitive);
        assert!(cache.cached_bytes() <= MAX_CACHED_BYTES);
        assert_eq!(
            cache.put(request(4), page(&["id"], 5, &big), true, &nothing_sensitive),
            CacheStore::TooLarge
        );
    }

    #[test]
    fn caching_can_be_disabled_per_connection_for_the_session() {
        let id = uuid::Uuid::new_v4();
        assert!(connection_cache_enabled(id));
        set_connection_cache_enabled(id, false);
        assert!(!connection_cache_enabled(id));
        assert!(connection_cache_enabled(uuid::Uuid::new_v4()));
        set_connection_cache_enabled(id, true);
        assert!(connection_cache_enabled(id));
    }
}
