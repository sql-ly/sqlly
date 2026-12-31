//! Hot against cold. Hot data is not billed by the gigabyte: it has to fit
//! the nodes' disks, so the hot window decides how many nodes to pay for.
//! Cold data stays in the persistent store, which holds everything anyway.

use super::{Decimal, Sku, bytes_to_gb};
use crate::RawTable;
use crate::text::entity;

/// Nodes a production engine has at least
/// (learn.microsoft.com/azure/data-explorer/pricing-calculator).
const MIN_NODES: u64 = 2;

/// A caching policy's hot window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotSpan {
    /// No policy, or one longer than any data: everything is hot.
    Everything,
    Days(Decimal),
}

/// Days in a `d.hh:mm:ss` timespan, `None` past a hundred years, which is
/// how the service writes "unlimited".
fn timespan_days(text: &str) -> Option<Option<Decimal>> {
    let (days, clock) = match text.trim().split_once('.') {
        Some((days, clock)) if !days.contains(':') => (days.parse::<u64>().ok()?, clock),
        _ => (0, text.trim()),
    };
    let mut parts = clock.split(':');
    let hours: u64 = parts.next()?.parse().ok()?;
    let minutes: u64 = parts.next()?.parse().ok()?;
    if parts.next().is_none() || hours > 23 || minutes > 59 {
        return None;
    }
    if days >= 36_500 {
        return Some(None);
    }
    let part = Decimal::whole(hours * 60 + minutes).over(Decimal::whole(1_440))?;
    Some(Decimal::whole(days).plus(part))
}

/// The hot window of a `CachingPolicy` column. `None` when it cannot be read.
pub fn hot_span(policy: Option<&str>) -> Option<HotSpan> {
    let text = policy
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != "null");
    let Some(text) = text else {
        return Some(HotSpan::Everything);
    };
    let json: serde_json::Value = serde_json::from_str(text).ok()?;
    let span = json.get("DataHotSpan")?;
    // Older clusters wrap the span as {"Value": "..."}.
    let span = span.get("Value").unwrap_or(span).as_str()?;
    Some(timespan_days(span)?.map_or(HotSpan::Everything, HotSpan::Days))
}

/// How long a retention policy keeps data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kept {
    /// So long that nothing is ever deleted, which is the service's default.
    Forever,
    Days(Decimal),
}

/// How long a `RetentionPolicy` column keeps data. `None` when it cannot be
/// read.
pub fn retention(policy: Option<&str>) -> Option<Kept> {
    let json: serde_json::Value = serde_json::from_str(policy?).ok()?;
    let days = timespan_days(json.get("SoftDeletePeriod")?.as_str()?)?;
    Some(days.map_or(Kept::Forever, Kept::Days))
}

/// Extent sizes by age in whole days, for one table or a whole database.
pub fn age_profile_command(database: &str, table: Option<&str>) -> String {
    let scope = match table {
        Some(table) => format!(".show table {} extents", entity(table)),
        None => format!(".show database {} extents", entity(database)),
    };
    format!(
        "{scope}\n| extend AgeDays = tolong((now() - MaxCreatedOn) / 1d)\n| summarize Extents = count(), OriginalSize = sum(OriginalSize), ExtentSize = sum(ExtentSize) by AgeDays\n| sort by AgeDays asc"
    )
}

/// What [`age_profile_command`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgeProfile {
    /// Age in days and stored bytes (data and index).
    slices: Vec<(u64, u64)>,
    /// Rows were missing or unreadable, so sums are a lower bound.
    pub partial: bool,
}

/// A size column. The service sends sizes as reals.
pub(super) fn bytes(table: &RawTable, row: usize, names: &[&str]) -> Option<u64> {
    table
        .number(row, names)
        .filter(|n| *n >= 0.0 && *n < 9e18)
        .map(|n| n.round() as u64)
}

impl AgeProfile {
    pub fn read(table: &RawTable) -> Self {
        let mut profile = Self {
            slices: Vec::new(),
            partial: table.truncated,
        };
        for row in 0..table.rows.len() {
            let age = table.integer(row, &["AgeDays"]);
            match (age, bytes(table, row, &["ExtentSize"])) {
                // A creation time in the future counts as today.
                (Some(age), Some(size)) => {
                    profile.slices.push((u64::try_from(age).unwrap_or(0), size))
                }
                _ => profile.partial = true,
            }
        }
        profile
    }

    pub fn is_empty(&self) -> bool {
        self.slices.is_empty()
    }

    /// Gigabytes younger than `days`.
    pub fn hot_gb(&self, days: u64) -> Decimal {
        self.sum(|age| age < days)
    }

    pub fn total_gb(&self) -> Decimal {
        self.sum(|_| true)
    }

    fn sum(&self, keep: impl Fn(u64) -> bool) -> Decimal {
        bytes_to_gb(
            self.slices
                .iter()
                .filter(|(age, _)| keep(*age))
                .fold(0_u64, |sum, (_, size)| sum.saturating_add(*size)),
        )
    }
}

/// Nodes whose disks hold `hot_gb`. `None` for a size without a published
/// local disk.
pub fn nodes_for_cache(hot_gb: Decimal, sku: &Sku) -> Option<u64> {
    Some(hot_gb.over(sku.cache_gb()?)?.ceil().max(MIN_NODES))
}

/// Percent of the nodes' cache `hot_gb` takes. Over 100 means part of the
/// hot window is being read from cold storage.
pub fn cache_utilization(hot_gb: Decimal, nodes: u64, sku: &Sku) -> Option<Decimal> {
    let room = sku.cache_gb()?.times(Decimal::whole(nodes))?;
    hot_gb.times(Decimal::whole(100))?.over(room)
}

/// The command that sets the hot window, for review in a query tab.
pub fn hot_window_script(database: &str, table: Option<&str>, days: u64) -> String {
    const REPLACES: &str = "// This sets the whole caching policy. Hot windows for a range of dates that the policy\n// has now may be lost: look at it with .show first, and add them here.\n";
    match table {
        Some(table) => format!(
            "{REPLACES}.alter table {}.{} policy caching hot = {days}d",
            entity(database),
            entity(table)
        ),
        None => format!(
            "{REPLACES}// Tables with a caching policy of their own keep it.\n.alter database {} policy caching hot = {days}d",
            entity(database)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::prices::tests::d;
    use super::super::sku;
    use super::*;

    #[test]
    fn reads_both_shapes_of_policy_and_never_guesses() {
        let days = |text| Some(HotSpan::Days(d(text)));
        assert_eq!(hot_span(Some(r#"{"DataHotSpan":"4.00:00:00"}"#)), days("4"));
        assert_eq!(
            hot_span(Some(r#"{"DataHotSpan":{"Value":"1.12:00:00"}}"#)),
            days("1.5")
        );
        assert_eq!(
            hot_span(Some(r#"{"DataHotSpan":"06:00:00"}"#)),
            days("0.25")
        );
        assert_eq!(hot_span(None), Some(HotSpan::Everything));
        assert_eq!(hot_span(Some("null")), Some(HotSpan::Everything));
        assert_eq!(
            hot_span(Some(r#"{"DataHotSpan":"3650000.00:00:00"}"#)),
            Some(HotSpan::Everything)
        );
        assert_eq!(hot_span(Some("{}")), None);
        assert_eq!(hot_span(Some("oops")), None);
        assert_eq!(
            retention(Some(r#"{"SoftDeletePeriod":"365.00:00:00"}"#)),
            Some(Kept::Days(d("365")))
        );
        // The service's default, which no table should be priced by.
        assert_eq!(
            retention(Some(r#"{"SoftDeletePeriod":"365000.00:00:00"}"#)),
            Some(Kept::Forever)
        );
        assert_eq!(retention(Some("null")), None);
        assert_eq!(retention(None), None);
    }

    #[test]
    fn a_shorter_window_is_measured_from_real_extents() {
        let gib = (1_u64 << 30).to_string();
        let table = RawTable::from_text(
            &["AgeDays", "ExtentSize"],
            &[
                &["0", &gib],
                &["6", &gib],
                &["7", &gib],
                &["40", &gib],
                &["-1", &gib],
            ],
        );
        let profile = AgeProfile::read(&table);
        assert!(!profile.partial);
        assert_eq!(profile.hot_gb(7), d("3"));
        assert_eq!(profile.hot_gb(8), d("4"));
        assert_eq!(profile.total_gb(), d("5"));
    }

    #[test]
    fn missing_columns_and_truncation_are_partial() {
        let mut table = RawTable::from_text(&["AgeDays"], &[&["1"]]);
        assert!(AgeProfile::read(&table).partial);
        table.rows.clear();
        assert!(!AgeProfile::read(&table).partial);
        table.truncated = true;
        assert!(AgeProfile::read(&table).partial);
    }

    #[test]
    fn nodes_follow_the_cache_but_not_below_two() {
        let small = sku("Standard_E8ads_v5").unwrap();
        // 300 GB of disk is 279.4 GB of 2^30 bytes, 95% of it 265.4.
        assert_eq!(nodes_for_cache(d("10"), small), Some(2));
        assert_eq!(nodes_for_cache(d("530"), small), Some(2));
        assert_eq!(nodes_for_cache(d("600"), small), Some(3));
        let used = cache_utilization(d("600"), 2, small).unwrap();
        assert!(used > d("113") && used < d("114"));
        let disk = sku("Standard_E8as_v5+1TB_PS").unwrap();
        assert_eq!(nodes_for_cache(d("10"), disk), None);
        assert_eq!(cache_utilization(d("10"), 0, small), None);
    }

    #[test]
    fn hostile_names_stay_inside_their_quotes() {
        let script = hot_window_script("d'b", Some("t']"), 3);
        assert!(script.ends_with(r".alter table ['d\'b'].['t\']'] policy caching hot = 3d"));
        assert!(script.contains("// This sets the whole caching policy."));
        assert!(
            age_profile_command("x", Some("a | drop"))
                .starts_with(".show table ['a | drop'] extents\n")
        );
        assert!(hot_window_script("a\nb", None, 1).ends_with(r"['a\nb'] policy caching hot = 1d"));
    }
}
