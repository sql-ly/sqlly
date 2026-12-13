//! App-side multi-column sort spec. The datatable owns a single primary key;
//! secondaries are applied as a stable pre-order of source rows.

use serde::{Deserialize, Serialize};
use sqlly_datatable::{CellValue, SortDirection, compare_cells};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SortKey {
    pub column: usize,
    pub descending: bool,
}

/// Ordered sort keys. `keys[0]` is the primary key (mirrors the grid's own
/// `GridState.sort`); `keys[1..]` are secondaries applied app-side as a
/// stable pre-order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SortSpec {
    pub keys: Vec<SortKey>,
}

impl SortSpec {
    pub fn primary(&self) -> Option<(usize, SortDirection)> {
        let key = self.keys.first()?;
        Some((
            key.column,
            if key.descending {
                SortDirection::Descending
            } else {
                SortDirection::Ascending
            },
        ))
    }

    pub fn secondaries(&self) -> &[SortKey] {
        self.keys.get(1..).unwrap_or(&[])
    }

    /// Absent → append asc; asc → desc; desc → remove.
    pub fn add_or_toggle(&mut self, column: usize) {
        if let Some(i) = self.keys.iter().position(|k| k.column == column) {
            if !self.keys[i].descending {
                self.keys[i].descending = true;
            } else {
                self.keys.remove(i);
            }
        } else {
            self.keys.push(SortKey {
                column,
                descending: false,
            });
        }
    }

    pub fn remove(&mut self, column: usize) {
        self.keys.retain(|k| k.column != column);
    }

    /// Called when the grid's own sort changes; keeps secondaries, drops a
    /// duplicate of the new primary. Clearing the grid sort clears the spec.
    pub fn set_primary(&mut self, primary: Option<(usize, SortDirection)>) {
        match primary {
            None => self.keys.clear(),
            Some((column, dir)) => {
                let key = SortKey {
                    column,
                    descending: matches!(dir, SortDirection::Descending),
                };
                if self.keys.is_empty() {
                    self.keys.push(key);
                    return;
                }
                self.keys[0] = key;
                let mut i = 1;
                while i < self.keys.len() {
                    if self.keys[i].column == column {
                        self.keys.remove(i);
                    } else {
                        i += 1;
                    }
                }
            }
        }
    }

    /// Stable order of `indices` by `keys[1..]` (last key first, so the first
    /// secondary dominates).
    pub fn order_secondary(&self, rows: &[Vec<CellValue>], indices: &mut [usize]) {
        if indices.len() <= 1 {
            return;
        }
        for key in self.secondaries().iter().rev() {
            sort_indices_by_column(rows, indices, key.column, key.descending);
        }
    }

    pub fn chip_text(&self, names: &[String]) -> String {
        let parts: Vec<String> = self
            .keys
            .iter()
            .map(|key| {
                let name = names
                    .get(key.column)
                    .cloned()
                    .unwrap_or_else(|| format!("col{}", key.column));
                let arrow = if key.descending { "↓" } else { "↑" };
                format!("{name} {arrow}")
            })
            .collect();
        crate::localization::format(
            "results.grid_sort.sort_chip",
            &[("column_directions", &parts.join(", "))],
        )
    }

    pub fn is_valid_for(&self, column_count: usize) -> bool {
        self.keys.iter().all(|k| k.column < column_count)
    }
}

/// Stable sort of `indices` by `column` using pre-extracted contiguous sort
/// keys (typed fast paths for homogeneous Integer/Decimal/Text/Date/Boolean
/// columns, with a contiguous-pointer generic fallback for mixed or ragged
/// columns). Using the input position `pos` as the tie-breaker preserves
/// stability without double pointer-chasing into `rows[idx][column]`.
fn sort_indices_by_column(
    rows: &[Vec<CellValue>],
    indices: &mut [usize],
    column: usize,
    descending: bool,
) {
    let first_non_null = indices.iter().find_map(|&idx| {
        let cell = rows.get(idx)?.get(column)?;
        (!matches!(cell, CellValue::None)).then_some(cell)
    });

    let Some(sample) = first_non_null else {
        // Every cell is either None or missing; check if any are missing (which
        // sort before CellValue::None in the generic comparator).
        let any_missing = indices
            .iter()
            .any(|&idx| rows.get(idx).and_then(|r| r.get(column)).is_none());
        if !any_missing {
            return;
        }
        sort_generic_by_column(rows, indices, column, descending);
        return;
    };

    let done = match sample {
        CellValue::Integer(_) => try_sort_typed(
            rows,
            indices,
            column,
            descending,
            |c| match c {
                CellValue::Integer(v) => Some(*v),
                _ => None,
            },
            Ord::cmp,
        ),
        CellValue::Decimal(_) => try_sort_typed(
            rows,
            indices,
            column,
            descending,
            |c| match c {
                CellValue::Decimal(v) => Some(*v),
                _ => None,
            },
            f64::total_cmp,
        ),
        CellValue::Date(_) => try_sort_typed(
            rows,
            indices,
            column,
            descending,
            |c| match c {
                CellValue::Date(v) => Some(*v),
                _ => None,
            },
            Ord::cmp,
        ),
        CellValue::Boolean(_) => try_sort_typed(
            rows,
            indices,
            column,
            descending,
            |c| match c {
                CellValue::Boolean(v) => Some(*v),
                _ => None,
            },
            Ord::cmp,
        ),
        CellValue::Text(_) => try_sort_typed(
            rows,
            indices,
            column,
            descending,
            |c| match c {
                CellValue::Text(s) => Some(s.as_str()),
                _ => None,
            },
            Ord::cmp,
        ),
        CellValue::ExactDecimal(_) | CellValue::None => false,
    };

    if !done {
        sort_generic_by_column(rows, indices, column, descending);
    }
}

fn try_sort_typed<'a, T: Copy>(
    rows: &'a [Vec<CellValue>],
    indices: &mut [usize],
    column: usize,
    descending: bool,
    extract: impl Fn(&'a CellValue) -> Option<T>,
    cmp_val: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> bool {
    let mut present: Vec<(T, usize, usize)> = Vec::with_capacity(indices.len());
    let mut nones: Vec<usize> = Vec::new();
    for (pos, &idx) in indices.iter().enumerate() {
        let Some(cell) = rows.get(idx).and_then(|row| row.get(column)) else {
            return false;
        };
        if matches!(cell, CellValue::None) {
            nones.push(idx);
        } else if let Some(v) = extract(cell) {
            present.push((v, pos, idx));
        } else {
            return false;
        }
    }
    if descending {
        present.sort_unstable_by(|a, b| cmp_val(&b.0, &a.0).then_with(|| a.1.cmp(&b.1)));
        let mut out = 0;
        for (_, _, idx) in present {
            indices[out] = idx;
            out += 1;
        }
        for idx in nones {
            indices[out] = idx;
            out += 1;
        }
    } else {
        present.sort_unstable_by(|a, b| cmp_val(&a.0, &b.0).then_with(|| a.1.cmp(&b.1)));
        let mut out = 0;
        for idx in nones {
            indices[out] = idx;
            out += 1;
        }
        for (_, _, idx) in present {
            indices[out] = idx;
            out += 1;
        }
    }
    true
}

fn sort_generic_by_column(
    rows: &[Vec<CellValue>],
    indices: &mut [usize],
    column: usize,
    descending: bool,
) {
    let mut keyed: Vec<(Option<&CellValue>, usize, usize)> = indices
        .iter()
        .enumerate()
        .map(|(pos, &idx)| (rows.get(idx).and_then(|row| row.get(column)), pos, idx))
        .collect();
    keyed.sort_unstable_by(|a, b| {
        let ord = match (a.0, b.0) {
            (Some(l), Some(r)) => compare_cells(l, r),
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Less,
            (Some(_), None) => std::cmp::Ordering::Greater,
        };
        let ord = if descending { ord.reverse() } else { ord };
        ord.then_with(|| a.1.cmp(&b.1))
    });
    for (dst, (_, _, idx)) in indices.iter_mut().zip(keyed) {
        *dst = idx;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(column: usize, descending: bool) -> SortKey {
        SortKey { column, descending }
    }

    #[test]
    fn add_toggle_remove_cycle() {
        let mut spec = SortSpec::default();
        spec.add_or_toggle(2);
        assert_eq!(spec.keys, vec![key(2, false)]);
        spec.add_or_toggle(2);
        assert_eq!(spec.keys, vec![key(2, true)]);
        spec.add_or_toggle(2);
        assert!(spec.keys.is_empty());
        spec.add_or_toggle(0);
        spec.add_or_toggle(1);
        spec.remove(0);
        assert_eq!(spec.keys, vec![key(1, false)]);
    }

    #[test]
    fn set_primary_drops_duplicate_secondary() {
        let mut spec = SortSpec {
            keys: vec![key(0, false), key(1, true), key(2, false)],
        };
        spec.set_primary(Some((1, SortDirection::Ascending)));
        assert_eq!(spec.keys, vec![key(1, false), key(2, false)]);
        spec.set_primary(None);
        assert!(spec.keys.is_empty());
    }

    #[test]
    fn order_secondary_is_stable_and_last_key_first() {
        let rows = vec![
            vec![CellValue::Text("a".into()), CellValue::Integer(1)],
            vec![CellValue::Text("a".into()), CellValue::Integer(2)],
            vec![CellValue::Text("b".into()), CellValue::Integer(1)],
            vec![CellValue::Text("b".into()), CellValue::Integer(2)],
        ];
        let spec = SortSpec {
            keys: vec![key(9, false), key(0, false), key(1, true)],
        };
        let mut indices: Vec<usize> = vec![0, 1, 2, 3];
        spec.order_secondary(&rows, &mut indices);
        assert_eq!(indices, vec![1, 0, 3, 2]);
    }

    #[test]
    fn chip_text_uses_names_and_arrows() {
        let spec = SortSpec {
            keys: vec![key(1, false), key(0, true)],
        };
        let names = vec!["id".into(), "name".into()];
        assert_eq!(spec.chip_text(&names), "Sort: name ↑, id ↓");
    }

    #[test]
    fn invalid_for_shorter_column_count() {
        let spec = SortSpec {
            keys: vec![key(0, false), key(2, true)],
        };
        assert!(spec.is_valid_for(3));
        assert!(!spec.is_valid_for(2));
        assert!(SortSpec::default().is_valid_for(0));
    }

    #[test]
    fn compare_matches_datatable() {
        let a = CellValue::Integer(2);
        let b = CellValue::Integer(10);
        let c = CellValue::None;
        let d = CellValue::Text("B".into());
        let e = CellValue::Text("a".into());
        assert_eq!(compare_cells(&a, &b), std::cmp::Ordering::Less);
        assert_eq!(compare_cells(&c, &a), std::cmp::Ordering::Less);
        assert_eq!(compare_cells(&d, &e), std::cmp::Ordering::Less);
        let rows = vec![vec![a.clone()], vec![b.clone()], vec![c.clone()]];
        let spec = SortSpec {
            keys: vec![key(0, false), key(0, false)],
        };
        let mut indices = vec![2, 1, 0];
        spec.order_secondary(&rows, &mut indices);
        assert_eq!(indices, vec![2, 0, 1]);
    }

    #[test]
    fn order_secondary_typed_fast_paths_preserve_null_order_and_stability() {
        let rows = vec![
            vec![CellValue::Integer(10), CellValue::Decimal(2.5)],
            vec![CellValue::None, CellValue::Decimal(1.0)],
            vec![CellValue::Integer(10), CellValue::None],
            vec![CellValue::Integer(-5), CellValue::Decimal(2.5)],
            vec![CellValue::None, CellValue::Decimal(3.0)],
        ];
        // Ascending: None rows stay in original relative order [1, 4], then -5 [3], then 10 [0, 2].
        let asc = SortSpec {
            keys: vec![key(9, false), key(0, false)],
        };
        let mut idx = vec![0, 1, 2, 3, 4];
        asc.order_secondary(&rows, &mut idx);
        assert_eq!(idx, vec![1, 4, 3, 0, 2]);

        // Descending: 10 [0, 2] (stable), then -5 [3], then None [1, 4] (stable).
        let desc = SortSpec {
            keys: vec![key(9, false), key(0, true)],
        };
        let mut idx = vec![0, 1, 2, 3, 4];
        desc.order_secondary(&rows, &mut idx);
        assert_eq!(idx, vec![0, 2, 3, 1, 4]);

        // Mixed numeric (Integer + Decimal) falls back to compare_cells cleanly.
        let mixed = vec![
            vec![CellValue::Decimal(1.5)],
            vec![CellValue::Integer(2)],
            vec![CellValue::None],
            vec![CellValue::Integer(1)],
        ];
        let spec = SortSpec {
            keys: vec![key(9, false), key(0, false)],
        };
        let mut idx = vec![0, 1, 2, 3];
        spec.order_secondary(&mixed, &mut idx);
        assert_eq!(idx, vec![2, 3, 0, 1]);
    }
}
