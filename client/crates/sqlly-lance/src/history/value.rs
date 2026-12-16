use std::cmp::Ordering;
use std::fmt;

use arrow::row::{RowConverter, SortField};
use arrow::util::display::{ArrayFormatter, FormatOptions};
use arrow_array::{Array, ArrayRef};
use arrow_schema::{DataType, SortOptions};

use super::{HistoryError, HistoryResult};

/// A canonical Arrow cell value used by keys and record diffs.
///
/// Equality includes the exact Arrow data type. Typed nulls therefore compare equal only when
/// their types also match, and a missing field is distinct from a present null. Float values use
/// Arrow's IEEE-754 total-order encoding: signed zeroes are distinct and NaNs compare equal only
/// when their complete bit patterns match. Timestamps compare their raw ticks together with unit
/// and timezone, with no implicit UTC conversion or precision loss. Lists, structs, dictionaries,
/// and fixed-size vectors are compared deeply through the same canonical encoding.
#[derive(Debug, Clone)]
pub struct HistoryValue {
    data_type: DataType,
    type_tag: String,
    canonical: Vec<u8>,
    text: String,
}

impl HistoryValue {
    pub fn from_arrow(array: &ArrayRef, row: usize) -> HistoryResult<Self> {
        if row >= array.len() {
            return Err(HistoryError::invalid(
                "row",
                format!("row {row} is outside an array of length {}", array.len()),
            ));
        }
        let single = array.slice(row, 1);
        let converter = RowConverter::new(vec![SortField::new_with_options(
            single.data_type().clone(),
            sort_options(),
        )])
        .map_err(|error| HistoryError::arrow("create history value encoder", error))?;
        let rows = converter
            .convert_columns(std::slice::from_ref(&single))
            .map_err(|error| HistoryError::arrow("encode history value", error))?;
        Self::from_encoded(&single, 0, rows.row(0).data().to_vec())
    }

    pub(crate) fn from_encoded(
        array: &ArrayRef,
        row: usize,
        canonical: Vec<u8>,
    ) -> HistoryResult<Self> {
        let formatter = ArrayFormatter::try_new(array.as_ref(), &FormatOptions::default())
            .map_err(|error| HistoryError::arrow("format history value", error))?;
        let data_type = array.data_type().clone();
        let type_tag = canonical_type_tag(&data_type);
        Ok(Self::from_parts(
            data_type,
            type_tag,
            canonical,
            formatter.value(row).to_string(),
        ))
    }

    pub(crate) fn from_parts(
        data_type: DataType,
        type_tag: String,
        canonical: Vec<u8>,
        text: String,
    ) -> Self {
        Self {
            data_type,
            type_tag,
            canonical,
            text,
        }
    }

    pub fn data_type(&self) -> &DataType {
        &self.data_type
    }

    /// Returns SHA-256 over the versioned domain, exact Arrow type, and canonical deep value.
    pub fn content_hash(&self) -> String {
        super::hash::sha256(&[
            b"sqlly-lance-history-value-v1",
            self.type_tag.as_bytes(),
            &self.canonical,
        ])
    }

    pub fn is_vector(&self) -> bool {
        matches!(self.data_type, DataType::FixedSizeList(_, _))
    }
}

impl fmt::Display for HistoryValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

impl PartialEq for HistoryValue {
    fn eq(&self, other: &Self) -> bool {
        self.type_tag == other.type_tag && self.canonical == other.canonical
    }
}

impl Eq for HistoryValue {}

impl PartialOrd for HistoryValue {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for HistoryValue {
    fn cmp(&self, other: &Self) -> Ordering {
        self.type_tag
            .cmp(&other.type_tag)
            .then_with(|| self.canonical.cmp(&other.canonical))
    }
}

impl std::hash::Hash for HistoryValue {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.type_tag.hash(state);
        self.canonical.hash(state);
    }
}

pub(crate) fn canonical_type_tag(data_type: &DataType) -> String {
    let mut digest = crate::hashing::DigestWriter::new();
    digest.data_type(data_type);
    digest.hex()
}

pub(crate) fn sort_options() -> SortOptions {
    SortOptions {
        descending: false,
        nulls_first: true,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    use std::sync::Arc;

    use arrow::buffer::OffsetBuffer;
    use arrow_array::{Int32Array, ListArray};
    use arrow_schema::Field;

    use super::*;

    fn hash_of(value: &HistoryValue) -> u64 {
        let mut hasher = DefaultHasher::new();
        value.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn eq_ord_and_hash_agree_on_nested_field_nullability_and_metadata() {
        let list = |nullable: bool, meta: Option<(&str, &str)>| -> ArrayRef {
            let mut field = Field::new("item", DataType::Int32, nullable);
            if let Some((k, v)) = meta {
                field = field.with_metadata(std::collections::HashMap::from([(
                    k.to_owned(),
                    v.to_owned(),
                )]));
            }
            let values = Arc::new(Int32Array::from(vec![1, 2]));
            let offsets = OffsetBuffer::new(vec![0, 2].into());
            Arc::new(ListArray::new(Arc::new(field), offsets, values, None))
        };

        let non_null = HistoryValue::from_arrow(&list(false, None), 0).unwrap();
        let nullable = HistoryValue::from_arrow(&list(true, None), 0).unwrap();
        let with_meta = HistoryValue::from_arrow(&list(false, Some(("k", "v"))), 0).unwrap();
        let same = HistoryValue::from_arrow(&list(false, None), 0).unwrap();

        assert_eq!(non_null, same);
        assert_eq!(non_null.cmp(&same), Ordering::Equal);
        assert_eq!(hash_of(&non_null), hash_of(&same));

        for distinct in [&nullable, &with_meta] {
            assert_ne!(&non_null, distinct);
            assert_ne!(non_null.cmp(distinct), Ordering::Equal);
            assert_ne!(non_null.content_hash(), distinct.content_hash());
        }
    }
}
