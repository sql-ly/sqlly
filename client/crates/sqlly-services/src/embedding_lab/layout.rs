//! How the vector column is stored, and dimension validation reported
//! separately for typed fixed-size lists and variable-length arrays.
//!
//! A fixed-size list carries its dimension in the schema, so every non-null
//! row has it; a mismatch there means the expected dimension differs from the
//! declared one. A variable-length list has no declared dimension, so each row
//! is checked on its own and empty arrays are counted apart.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sqlly_lance::DataType;

/// Distinct variable-array lengths listed before the rest are folded into
/// [`VariableLengthDimensionCheck::other_length_rows`].
pub const MAX_LENGTH_BUCKETS: usize = 32;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorStorageKind {
    /// `FixedSizeList<Float32, N>`: the dimension is part of the type.
    FixedSizeList,
    /// `List<Float32>`: each row may have any length.
    VariableList,
    /// `LargeList<Float32>`: variable length with 64-bit offsets.
    LargeVariableList,
    /// Any other type; rows read as missing.
    #[default]
    Unsupported,
}

impl VectorStorageKind {
    pub fn of(data_type: &DataType) -> Self {
        match data_type {
            DataType::FixedSizeList(..) => Self::FixedSizeList,
            DataType::List(_) => Self::VariableList,
            DataType::LargeList(_) => Self::LargeVariableList,
            _ => Self::Unsupported,
        }
    }

    pub fn is_variable(self) -> bool {
        matches!(self, Self::VariableList | Self::LargeVariableList)
    }
}

/// Rows read through a typed fixed-size list.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedSizeDimensionCheck {
    pub schema_dimensions: Option<usize>,
    pub rows_checked: usize,
    /// Non-zero only when the expected dimension differs from the schema's.
    pub dimension_mismatches: usize,
}

/// Rows read through a variable-length list, validated one by one.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableLengthDimensionCheck {
    pub rows_checked: usize,
    /// Includes empty arrays.
    pub dimension_mismatches: usize,
    pub empty_arrays: usize,
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    /// Rows per observed length, for up to [`MAX_LENGTH_BUCKETS`] lengths.
    pub length_counts: BTreeMap<usize, usize>,
    /// Rows whose length was not listed because the bucket cap was reached.
    pub other_length_rows: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorLayoutProfile {
    pub storage: VectorStorageKind,
    pub expected_dimensions: usize,
    /// True when the expected dimension came from the fixed-size schema
    /// rather than from the request.
    pub expected_from_schema: bool,
    /// Present for a fixed-size column, or when fixed-size rows were read.
    pub fixed_size: Option<FixedSizeDimensionCheck>,
    /// Present for a variable-length column, or when such rows were read.
    pub variable_length: Option<VariableLengthDimensionCheck>,
}

/// Which list type a row was read through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowLayout {
    Fixed,
    Variable,
}

/// Per-pass counters behind [`VectorLayoutProfile`].
#[derive(Debug, Default)]
pub(super) struct LayoutCounts {
    fixed_rows: usize,
    fixed_mismatches: usize,
    variable: VariableLengthDimensionCheck,
}

impl LayoutCounts {
    pub(super) fn record(&mut self, layout: RowLayout, length: usize, expected: usize) {
        match layout {
            RowLayout::Fixed => {
                self.fixed_rows += 1;
                if length != expected {
                    self.fixed_mismatches += 1;
                }
            }
            RowLayout::Variable => {
                let check = &mut self.variable;
                check.rows_checked += 1;
                if length != expected {
                    check.dimension_mismatches += 1;
                }
                if length == 0 {
                    check.empty_arrays += 1;
                }
                check.min_length = Some(check.min_length.map_or(length, |min| min.min(length)));
                check.max_length = Some(check.max_length.map_or(length, |max| max.max(length)));
                if let Some(count) = check.length_counts.get_mut(&length) {
                    *count += 1;
                } else if check.length_counts.len() < MAX_LENGTH_BUCKETS {
                    check.length_counts.insert(length, 1);
                } else {
                    check.other_length_rows += 1;
                }
            }
        }
    }

    pub(super) fn into_profile(
        self,
        data_type: &DataType,
        expected_dimensions: usize,
        expected_from_schema: bool,
    ) -> VectorLayoutProfile {
        let storage = VectorStorageKind::of(data_type);
        let schema_dimensions = match data_type {
            DataType::FixedSizeList(_, size) => usize::try_from(*size).ok(),
            _ => None,
        };
        let fixed_size = (storage == VectorStorageKind::FixedSizeList || self.fixed_rows > 0)
            .then_some(FixedSizeDimensionCheck {
                schema_dimensions,
                rows_checked: self.fixed_rows,
                dimension_mismatches: self.fixed_mismatches,
            });
        let variable_length =
            (storage.is_variable() || self.variable.rows_checked > 0).then_some(self.variable);
        VectorLayoutProfile {
            storage,
            expected_dimensions,
            expected_from_schema,
            fixed_size,
            variable_length,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sqlly_lance::DataType;

    use super::*;

    fn item() -> Arc<arrow_schema::Field> {
        Arc::new(arrow_schema::Field::new("item", DataType::Float32, true))
    }

    #[test]
    fn fixed_rows_only_mismatch_when_the_expected_dimension_differs() {
        let mut counts = LayoutCounts::default();
        for _ in 0..3 {
            counts.record(RowLayout::Fixed, 4, 8);
        }
        let profile = counts.into_profile(&DataType::FixedSizeList(item(), 4), 8, false);
        assert_eq!(profile.storage, VectorStorageKind::FixedSizeList);
        let fixed = profile.fixed_size.unwrap();
        assert_eq!(fixed.schema_dimensions, Some(4));
        assert_eq!((fixed.rows_checked, fixed.dimension_mismatches), (3, 3));
        assert!(profile.variable_length.is_none());
    }

    #[test]
    fn variable_rows_track_lengths_empties_and_the_bucket_cap() {
        let mut counts = LayoutCounts::default();
        counts.record(RowLayout::Variable, 3, 3);
        counts.record(RowLayout::Variable, 3, 3);
        counts.record(RowLayout::Variable, 0, 3);
        for length in 10..(10 + MAX_LENGTH_BUCKETS + 2) {
            counts.record(RowLayout::Variable, length, 3);
        }
        let profile = counts.into_profile(&DataType::List(item()), 3, false);
        assert!(profile.fixed_size.is_none());
        let variable = profile.variable_length.unwrap();
        assert_eq!(variable.rows_checked, 3 + MAX_LENGTH_BUCKETS + 2);
        assert_eq!(variable.empty_arrays, 1);
        assert_eq!(variable.dimension_mismatches, 1 + MAX_LENGTH_BUCKETS + 2);
        assert_eq!(variable.min_length, Some(0));
        assert_eq!(variable.length_counts.get(&3), Some(&2));
        assert_eq!(variable.length_counts.len(), MAX_LENGTH_BUCKETS);
        assert_eq!(variable.other_length_rows, 4);
    }
}
