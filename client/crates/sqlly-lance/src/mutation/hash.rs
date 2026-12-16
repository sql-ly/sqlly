//! Operation tokens that bind a preview to its exact target, head, and intent.
//!
//! Tokens live only in process memory (approvals are never persisted), so changing the encoding
//! needs no migration. Batch column types use the crate-owned canonical type encoding; before
//! 2026-12-04 they were hashed from Arrow's `Debug` output, so append tokens differ from builds
//! before that date while delete/update/restore tokens are unchanged.

use arrow::array::ArrayData;
use arrow_array::{Array, RecordBatch};
use arrow_schema::{DataType, IntervalUnit};

use super::{
    ColumnChange, MergeMatched, MergeNotMatched, MergeOptions, MutationIntent, MutationTarget,
    NewColumn, NewColumnValue,
};
use crate::hashing::DigestWriter;

pub(super) fn operation_hash(
    target: &MutationTarget,
    observed_head_version: u64,
    intent: &MutationIntent,
) -> String {
    let mut hash = DigestWriter::new();
    hash.bytes(b"sqlly-lance-mutation-v1\0");
    hash.text(match target.backend {
        crate::BackendKind::RawLance => "raw_lance",
        crate::BackendKind::EmbeddedLanceDb => "embedded_lancedb",
    });
    hash.text(&target.path.to_string_lossy());
    hash.text(&target.table);
    hash.u64(observed_head_version);
    match intent {
        MutationIntent::Append { batches, .. } => {
            hash.text("append");
            hash.u64(batches.len() as u64);
            for batch in batches {
                hash_batch(&mut hash, batch);
            }
        }
        MutationIntent::Delete {
            predicate,
            expected_count,
            ..
        } => {
            hash.text("delete");
            hash.text(predicate);
            hash.u64(*expected_count);
        }
        MutationIntent::Update {
            predicate,
            assignments,
            expected_count,
            ..
        } => {
            hash.text("update");
            hash.text(predicate);
            hash.u64(assignments.len() as u64);
            for (column, expression) in assignments {
                hash.text(column);
                hash.text(expression);
            }
            hash.u64(*expected_count);
        }
        MutationIntent::Restore { version, .. } => {
            hash.text("restore");
            hash.u64(*version);
        }
        MutationIntent::Merge {
            batches, options, ..
        } => {
            hash.text("merge");
            hash_merge_options(&mut hash, options);
            hash.u64(batches.len() as u64);
            for batch in batches {
                hash_batch(&mut hash, batch);
            }
        }
        MutationIntent::AddColumns { columns, .. } => {
            hash.text("add_columns");
            hash.u64(columns.len() as u64);
            for column in columns {
                hash_new_column(&mut hash, column);
            }
        }
        MutationIntent::DropColumns { columns, .. } => {
            hash.text("drop_columns");
            hash.u64(columns.len() as u64);
            for column in columns {
                hash.text(column);
            }
        }
        MutationIntent::AlterColumns { changes, .. } => {
            hash.text("alter_columns");
            hash.u64(changes.len() as u64);
            for change in changes {
                hash_column_change(&mut hash, change);
            }
        }
    }
    hash.hex()
}

fn hash_merge_options(hash: &mut DigestWriter, options: &MergeOptions) {
    hash.u64(options.key_columns.len() as u64);
    for key in &options.key_columns {
        hash.text(key);
    }
    hash.text(match options.when_matched {
        MergeMatched::UpdateAll => "update_all",
        MergeMatched::DoNothing => "do_nothing",
    });
    hash.text(match options.when_not_matched {
        MergeNotMatched::InsertAll => "insert_all",
        MergeNotMatched::DoNothing => "do_nothing",
    });
    hash.text(match options.duplicate_keys {
        super::DuplicateKeyPolicy::Reject => "reject",
        super::DuplicateKeyPolicy::KeepFirst => "keep_first",
    });
    hash.text(match options.null_keys {
        super::NullKeyPolicy::Reject => "reject",
        super::NullKeyPolicy::TreatAsUnmatched => "treat_as_unmatched",
    });
}

fn hash_new_column(hash: &mut DigestWriter, column: &NewColumn) {
    hash.text(&column.name);
    match &column.value {
        NewColumnValue::AllNulls { data_type } => {
            hash.text("nulls");
            hash.data_type(data_type);
        }
        NewColumnValue::SqlExpression { expression } => {
            hash.text("expression");
            hash.text(expression);
        }
    }
}

fn hash_column_change(hash: &mut DigestWriter, change: &ColumnChange) {
    hash.text(&change.column);
    hash.optional_text(change.rename.as_deref());
    match &change.cast_to {
        Some(data_type) => {
            hash.u64(1);
            hash.data_type(data_type);
        }
        None => hash.u64(0),
    }
    hash.u64(match change.nullable {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    });
}

fn hash_batch(hash: &mut DigestWriter, batch: &RecordBatch) {
    hash.u64(batch.num_rows() as u64);
    hash.u64(batch.num_columns() as u64);
    let schema = batch.schema();
    hash.metadata(schema.metadata());
    for (field, column) in schema.fields().iter().zip(batch.columns()) {
        hash.field(field);
        hash_array(hash, &column.to_data());
    }
}

fn fixed_width_bytes(data_type: &DataType) -> Option<usize> {
    Some(match data_type {
        DataType::Int8 | DataType::UInt8 => 1,
        DataType::Int16 | DataType::UInt16 | DataType::Float16 => 2,
        DataType::Int32
        | DataType::UInt32
        | DataType::Float32
        | DataType::Date32
        | DataType::Time32(_)
        | DataType::Interval(IntervalUnit::YearMonth)
        | DataType::Decimal32(_, _) => 4,
        DataType::Int64
        | DataType::UInt64
        | DataType::Float64
        | DataType::Date64
        | DataType::Time64(_)
        | DataType::Timestamp(_, _)
        | DataType::Duration(_)
        | DataType::Interval(IntervalUnit::DayTime)
        | DataType::Decimal64(_, _) => 8,
        DataType::Decimal128(_, _) | DataType::Interval(IntervalUnit::MonthDayNano) => 16,
        DataType::Decimal256(_, _) => 32,
        DataType::FixedSizeBinary(width) => usize::try_from(*width).ok()?,
        DataType::Dictionary(key, _) => return fixed_width_bytes(key),
        _ => return None,
    })
}

fn hash_array(hash: &mut DigestWriter, data: &ArrayData) {
    hash.data_type(data.data_type());
    hash.u64(data.len() as u64);
    let offset = data.offset();
    let len = data.len();
    let buffers = data.buffers();
    hash.u64(buffers.len() as u64);

    if let Some(width) = fixed_width_bytes(data.data_type())
        && buffers.len() == 1
    {
        let start = offset.saturating_mul(width);
        let end = offset.saturating_add(len).saturating_mul(width);
        let raw = buffers[0].as_slice();
        if let Some(active) = raw.get(start..end) {
            hash.bytes_with_length(active);
        } else {
            hash.u64(offset as u64);
            hash.bytes_with_length(raw);
        }
    } else if matches!(data.data_type(), DataType::Boolean) && buffers.len() == 1 {
        let start = offset / 8;
        let end = offset.saturating_add(len).div_ceil(8);
        let raw = buffers[0].as_slice();
        hash.u64((offset % 8) as u64);
        hash.bytes_with_length(raw.get(start..end).unwrap_or(raw));
    } else if matches!(data.data_type(), DataType::Utf8 | DataType::Binary) && buffers.len() == 2 {
        hash_var_binary_i32(
            hash,
            offset,
            len,
            buffers[0].as_slice(),
            buffers[1].as_slice(),
        );
    } else if matches!(
        data.data_type(),
        DataType::LargeUtf8 | DataType::LargeBinary
    ) && buffers.len() == 2
    {
        hash_var_binary_i64(
            hash,
            offset,
            len,
            buffers[0].as_slice(),
            buffers[1].as_slice(),
        );
    } else {
        hash.u64(offset as u64);
        for buffer in buffers {
            hash.bytes_with_length(buffer.as_slice());
        }
    }

    match data.nulls() {
        Some(nulls) => {
            hash.u64(1);
            let bit_offset = nulls.offset();
            let bit_len = nulls.len();
            hash.u64((bit_offset % 8) as u64);
            hash.u64(bit_len as u64);
            let start = bit_offset / 8;
            let end = bit_offset.saturating_add(bit_len).div_ceil(8);
            let raw = nulls.buffer().as_slice();
            hash.bytes_with_length(raw.get(start..end).unwrap_or(raw));
        }
        None => hash.u64(0),
    }

    let children = data.child_data();
    hash.u64(children.len() as u64);
    if let DataType::FixedSizeList(_, width) = data.data_type()
        && let Ok(width) = usize::try_from(*width)
        && children.len() == 1
    {
        let start = offset.saturating_mul(width);
        let child_len = len.saturating_mul(width);
        let child = &children[0];
        if start.saturating_add(child_len) <= child.len() {
            let sliced = child.slice(start, child_len);
            hash_array(hash, &sliced);
            return;
        }
    }
    for child in children {
        hash_array(hash, child);
    }
}

fn hash_var_binary_i32(
    hash: &mut DigestWriter,
    offset: usize,
    len: usize,
    offsets_raw: &[u8],
    values_raw: &[u8],
) {
    if len == 0 {
        hash.bytes_with_length(&[]);
        hash.bytes_with_length(&[]);
        return;
    }
    let start_byte = offset.saturating_mul(4);
    let end_byte = offset
        .saturating_add(len)
        .saturating_add(1)
        .saturating_mul(4);
    if let Some(active_offsets) = offsets_raw.get(start_byte..end_byte)
        && active_offsets.len() >= 8
    {
        let first = i32::from_ne_bytes(active_offsets[..4].try_into().unwrap());
        let last = i32::from_ne_bytes(
            active_offsets[active_offsets.len() - 4..]
                .try_into()
                .unwrap(),
        );
        if let (Ok(first), Ok(last)) = (usize::try_from(first), usize::try_from(last))
            && let Some(active_values) = values_raw.get(first..last)
        {
            hash.bytes_with_length(active_offsets);
            hash.bytes_with_length(active_values);
            return;
        }
    }
    hash.u64(offset as u64);
    hash.bytes_with_length(offsets_raw);
    hash.bytes_with_length(values_raw);
}

fn hash_var_binary_i64(
    hash: &mut DigestWriter,
    offset: usize,
    len: usize,
    offsets_raw: &[u8],
    values_raw: &[u8],
) {
    if len == 0 {
        hash.bytes_with_length(&[]);
        hash.bytes_with_length(&[]);
        return;
    }
    let start_byte = offset.saturating_mul(8);
    let end_byte = offset
        .saturating_add(len)
        .saturating_add(1)
        .saturating_mul(8);
    if let Some(active_offsets) = offsets_raw.get(start_byte..end_byte)
        && active_offsets.len() >= 16
    {
        let first = i64::from_ne_bytes(active_offsets[..8].try_into().unwrap());
        let last = i64::from_ne_bytes(
            active_offsets[active_offsets.len() - 8..]
                .try_into()
                .unwrap(),
        );
        if let (Ok(first), Ok(last)) = (usize::try_from(first), usize::try_from(last))
            && let Some(active_values) = values_raw.get(first..last)
        {
            hash.bytes_with_length(active_offsets);
            hash.bytes_with_length(active_values);
            return;
        }
    }
    hash.u64(offset as u64);
    hash.bytes_with_length(offsets_raw);
    hash.bytes_with_length(values_raw);
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::Arc;

    use arrow_array::{Int32Array, RecordBatch, StringArray};
    use arrow_schema::{DataType, Field, Schema};

    use super::operation_hash;
    use crate::BackendKind;
    use crate::mutation::{MutationIntent, MutationTarget};

    fn pinned_target() -> MutationTarget {
        MutationTarget {
            backend: BackendKind::RawLance,
            path: PathBuf::from("/pinned/items.lance"),
            table: "items".to_owned(),
        }
    }

    fn pinned_batch() -> RecordBatch {
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("label", DataType::Utf8, true),
        ]));
        RecordBatch::try_new(
            schema,
            vec![
                Arc::new(Int32Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec![Some("a"), None])),
            ],
        )
        .unwrap()
    }

    /// Digests computed before the hand-rolled SHA-256 was replaced by `sha2`; the byte stream
    /// for these intents is unchanged, so the tokens must be too.
    #[test]
    fn operation_tokens_match_digests_pinned_before_the_sha2_switch() {
        let target = pinned_target();
        let mut assignments = BTreeMap::new();
        assignments.insert("label".to_owned(), "'x'".to_owned());
        let cases = [
            (
                MutationIntent::delete("items", "id = 1", 1),
                "55f1af3ee370cf55ff7fcc1f23134b56b0464527d67f6c285fb38343db097500",
            ),
            (
                MutationIntent::update("items", "id = 2", assignments, 1),
                "d4b262e3465b18c9bafd75fd3d9d62ac65ee801cf6075d4ef8d13b5be35bfe32",
            ),
            (
                MutationIntent::restore("items", 3),
                "2446dfe126a4420fdf4a660559be6bf12f9e30400c24c38da70ebb4935b097a8",
            ),
        ];
        for (intent, expected) in cases {
            assert_eq!(operation_hash(&target, 7, &intent), expected, "{intent:?}");
        }
    }

    #[test]
    fn append_tokens_depend_on_values_and_canonical_types() {
        let target = pinned_target();
        let base = operation_hash(
            &target,
            7,
            &MutationIntent::append("items", vec![pinned_batch()]),
        );
        assert_eq!(
            base,
            operation_hash(
                &target,
                7,
                &MutationIntent::append("items", vec![pinned_batch()])
            )
        );
        let schema = Arc::new(Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("label", DataType::Utf8, true),
        ]));
        let widened = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(arrow_array::Int64Array::from(vec![1, 2])),
                Arc::new(StringArray::from(vec![Some("a"), None])),
            ],
        )
        .unwrap();
        assert_ne!(
            base,
            operation_hash(&target, 7, &MutationIntent::append("items", vec![widened]))
        );
        assert_ne!(
            base,
            operation_hash(
                &target,
                8,
                &MutationIntent::append("items", vec![pinned_batch()])
            )
        );
    }

    #[test]
    fn sliced_fixed_width_arrays_hash_only_their_active_range() {
        let target = pinned_target();
        let schema = Arc::new(Schema::new(vec![Field::new("id", DataType::Int32, false)]));
        let full_a = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int32Array::from(vec![999, 10, 20, 888]))],
        )
        .unwrap();
        let full_b = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(Int32Array::from(vec![111, 10, 20, 222]))],
        )
        .unwrap();
        let exact =
            RecordBatch::try_new(schema, vec![Arc::new(Int32Array::from(vec![10, 20]))]).unwrap();

        let hash_a = operation_hash(
            &target,
            1,
            &MutationIntent::append("items", vec![full_a.slice(1, 2)]),
        );
        let hash_b = operation_hash(
            &target,
            1,
            &MutationIntent::append("items", vec![full_b.slice(1, 2)]),
        );
        let hash_exact = operation_hash(&target, 1, &MutationIntent::append("items", vec![exact]));
        assert_eq!(hash_a, hash_b);
        assert_eq!(hash_a, hash_exact);
    }
}
