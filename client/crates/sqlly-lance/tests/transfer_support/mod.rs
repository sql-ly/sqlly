//! Fixtures shared by the transfer, conversion and chunked-import tests.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use arrow_array::{
    ArrayRef, BinaryArray, Decimal128Array, FixedSizeListArray, Float32Array, Int32Array,
    Int64Array, RecordBatch, RecordBatchIterator, StringArray, StructArray,
};
use arrow_schema::{DataType, Field, Fields, Schema, SchemaRef};

/// Three rows covering Unicode, `""` vs null, decimals, binary, a nested
/// struct, a fixed-size vector, and schema plus field metadata.
pub fn rich_batch() -> RecordBatch {
    let struct_fields = Fields::from(vec![
        Field::new("category", DataType::Utf8, true),
        Field::new("rank", DataType::Int64, true),
    ]);
    let vector_element = Arc::new(Field::new("item", DataType::Float32, true));
    let schema = Arc::new(
        Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("text", DataType::Utf8, true).with_metadata(HashMap::from([(
                "sqlly.note".to_owned(),
                "document body".to_owned(),
            )])),
            Field::new("amount", DataType::Decimal128(20, 2), true),
            Field::new("payload", DataType::Binary, true),
            Field::new("attributes", DataType::Struct(struct_fields.clone()), true),
            Field::new(
                "embedding",
                DataType::FixedSizeList(vector_element.clone(), 2),
                true,
            ),
        ])
        .with_metadata(HashMap::from([(
            "sqlly.fixture".to_owned(),
            "rich".to_owned(),
        )])),
    );
    let decimals = Decimal128Array::from(vec![Some(12_345), Some(-50), None])
        .with_precision_and_scale(20, 2)
        .unwrap();
    let attributes = StructArray::new(
        struct_fields,
        vec![
            Arc::new(StringArray::from(vec![Some("α"), None, Some("東京")])) as ArrayRef,
            Arc::new(Int64Array::from(vec![Some(7), Some(8), None])) as ArrayRef,
        ],
        None,
    );
    let vectors = FixedSizeListArray::try_new(
        vector_element,
        2,
        Arc::new(Float32Array::from(vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0])),
        None,
    )
    .unwrap();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from(vec![1, 2, 3])),
            Arc::new(StringArray::from(vec![
                Some("hello 世界 🚀"),
                Some(""),
                None,
            ])),
            Arc::new(decimals),
            Arc::new(BinaryArray::from(vec![
                Some(&[0, 1, 255][..]),
                Some(&[][..]),
                None,
            ])),
            Arc::new(attributes),
            Arc::new(vectors),
        ],
    )
    .unwrap()
}

/// `rows` rows of `id` (1-based) and `text`, where row 2 is `""` and row 3 is
/// null.
pub fn simple_batch(rows: i32) -> RecordBatch {
    let schema = simple_schema();
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(Int32Array::from_iter_values(1..=rows)),
            Arc::new(StringArray::from(
                (1..=rows)
                    .map(|id| match id {
                        2 => Some("".to_owned()),
                        3 => None,
                        _ => Some(format!("row {id} 世界")),
                    })
                    .collect::<Vec<_>>(),
            )),
        ],
    )
    .unwrap()
}

pub fn simple_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("id", DataType::Int32, false),
        Field::new("text", DataType::Utf8, true),
    ]))
}

pub fn write_parquet(path: &Path, batch: &RecordBatch) {
    let file = fs::File::create(path).unwrap();
    let mut writer = parquet::arrow::ArrowWriter::try_new(file, batch.schema(), None).unwrap();
    writer.write(batch).unwrap();
    writer.close().unwrap();
}

pub fn write_jsonl(path: &Path, rows: std::ops::RangeInclusive<i32>) {
    let text = rows
        .map(|id| format!("{{\"id\":{id},\"text\":\"row {id}\"}}\n"))
        .collect::<String>();
    fs::write(path, text).unwrap();
}

pub async fn create_lance_table(root: &Path, name: &str, batch: RecordBatch) {
    let connection = lancedb::connect(root.to_str().unwrap())
        .execute()
        .await
        .unwrap();
    let schema = batch.schema();
    connection
        .create_table(
            name,
            Box::new(RecordBatchIterator::new(
                vec![Ok(batch)].into_iter(),
                schema,
            )) as Box<dyn arrow_array::RecordBatchReader + Send>,
        )
        .execute()
        .await
        .unwrap();
}

/// Every row of a raw Lance dataset, in scan order.
pub async fn read_lance(path: &Path) -> Vec<RecordBatch> {
    use futures::TryStreamExt;
    let dataset = lance::Dataset::open(path.to_str().unwrap()).await.unwrap();
    dataset
        .scan()
        .try_into_stream()
        .await
        .unwrap()
        .try_collect()
        .await
        .unwrap()
}

pub fn int32_column(batches: &[RecordBatch], name: &str) -> Vec<i32> {
    batches
        .iter()
        .flat_map(|batch| {
            batch
                .column_by_name(name)
                .unwrap()
                .as_any()
                .downcast_ref::<Int32Array>()
                .unwrap()
                .values()
                .to_vec()
        })
        .collect()
}

/// Names of entries directly under `directory`, sorted.
pub fn entries(directory: &Path) -> Vec<String> {
    let mut names = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}
