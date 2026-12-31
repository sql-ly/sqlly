//! `.show capacity`: how many slots each kind of operation has, and how many
//! are taken right now.

use crate::RawTable;

pub const SHOW_CAPACITY: &str = ".show capacity";

/// Share of the slots in use from which SQLLY calls an operation nearly
/// full. SQLLY's own line, not the cluster's.
const TIGHT: f64 = 0.8;

#[derive(Clone, Debug, PartialEq)]
pub struct CapacityRow {
    /// As the cluster spells it (`Ingestions`, `ExtentsMerge`).
    pub resource: String,
    pub total: Option<i64>,
    pub consumed: Option<i64>,
    pub remaining: Option<i64>,
    /// The policy that sets the limit. Not every version reports it.
    pub origin: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Headroom {
    /// Every slot is taken: more work of this kind is refused or waits.
    Full,
    Tight,
    Free,
    /// The cluster allows none of this operation.
    NoSlots,
    /// The cluster did not report enough to tell.
    Unknown,
}

impl CapacityRow {
    /// Slots left, worked out from the other two when it is not reported.
    pub fn left(&self) -> Option<i64> {
        self.remaining
            .or_else(|| Some(self.total?.saturating_sub(self.consumed?)))
    }

    pub fn used_fraction(&self) -> Option<f64> {
        let total = self.total.filter(|t| *t > 0)?;
        let used = self
            .consumed
            .or_else(|| self.remaining.map(|r| total.saturating_sub(r)))?;
        Some((used as f64 / total as f64).clamp(0.0, 1.0))
    }

    pub fn headroom(&self) -> Headroom {
        if self.total.is_some_and(|t| t <= 0) {
            return Headroom::NoSlots;
        }
        match (self.left(), self.used_fraction()) {
            (Some(left), _) if left <= 0 => Headroom::Full,
            (Some(_), Some(used)) if used >= TIGHT => Headroom::Tight,
            (Some(_), Some(_)) => Headroom::Free,
            // Slots left out of an unknown total may still be nearly none.
            _ => Headroom::Unknown,
        }
    }
}

/// Fullest first, so the limit being hit is at the top.
pub fn parse(table: &RawTable) -> Vec<CapacityRow> {
    let mut rows: Vec<CapacityRow> = (0..table.rows.len())
        .filter_map(|row| {
            Some(CapacityRow {
                resource: table.text(row, &["Resource"])?,
                total: table.integer(row, &["Total"]),
                consumed: table.integer(row, &["Consumed"]),
                remaining: table.integer(row, &["Remaining"]),
                origin: table.text(row, &["Origin"]),
            })
        })
        .collect();
    let used = |row: &CapacityRow| row.used_fraction().unwrap_or(-1.0);
    rows.sort_by(|a, b| {
        used(b)
            .total_cmp(&used(a))
            .then_with(|| a.resource.cmp(&b.resource))
    });
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_slots_come_first_whatever_the_column_order() {
        let rows = parse(&RawTable::from_text(
            &["Remaining", "Resource", "Total", "Consumed"],
            &[
                &["575", "ingestions", "576", "1"],
                &["0", "data-export", "4", "4"],
                &["1", "extents-merge", "10", "9"],
            ],
        ));
        let read: Vec<_> = rows
            .iter()
            .map(|r| (r.resource.as_str(), r.headroom()))
            .collect();
        assert_eq!(
            read,
            [
                ("data-export", Headroom::Full),
                ("extents-merge", Headroom::Tight),
                ("ingestions", Headroom::Free),
            ]
        );
        assert_eq!(rows[0].origin, None);
    }

    #[test]
    fn a_missing_column_is_unknown_never_free() {
        let rows = parse(&RawTable::from_text(
            &["Resource", "Total"],
            &[&["ingestions", "576"], &["table-purge", "0"]],
        ));
        assert_eq!(rows[0].headroom(), Headroom::Unknown);
        assert_eq!(rows[0].used_fraction(), None);
        assert_eq!(rows[1].headroom(), Headroom::NoSlots);
        let rows = parse(&RawTable::from_text(
            &["Resource", "Remaining"],
            &[&["ingestions", "1"], &["exports", "0"]],
        ));
        for row in rows {
            let expected = match row.resource.as_str() {
                "exports" => Headroom::Full,
                _ => Headroom::Unknown,
            };
            assert_eq!(row.headroom(), expected, "{}", row.resource);
        }
    }

    #[test]
    fn remaining_is_worked_out_only_from_reported_numbers() {
        let rows = parse(&RawTable::from_text(
            &["Resource", "Total", "Consumed"],
            &[&["ingestions", "10", "10"]],
        ));
        assert_eq!(rows[0].left(), Some(0));
        assert_eq!(rows[0].headroom(), Headroom::Full);
    }
}
