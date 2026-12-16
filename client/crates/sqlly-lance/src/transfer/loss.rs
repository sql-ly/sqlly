use std::collections::HashMap;

use arrow_schema::{Field, Schema};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LossKind {
    /// The column is absent from the output.
    ColumnMissing,
    /// The physical type changed (for example `Utf8` became `LargeUtf8`).
    TypeChanged,
    /// Same physical type, but nested field names, nested nullability or
    /// nested metadata changed.
    NestedFieldChanged,
    /// A non-nullable column became nullable, or the reverse.
    NullabilityChanged,
    /// A field metadata key was dropped or its value changed.
    FieldMetadataChanged,
    /// A schema-level metadata key was dropped or its value changed.
    SchemaMetadataChanged,
}

/// One difference between the source schema and the reopened output schema.
/// Losses are measured, never assumed: an empty list means the output schema
/// matched in every compared respect.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionLoss {
    pub kind: LossKind,
    /// `None` for schema-level metadata.
    pub column: Option<String>,
    pub detail: String,
}

/// Column names, order and physical types agree, ignoring nested names,
/// nullability and metadata (those are losses, not value changes).
pub(super) fn physical_types_match(source: &Schema, output: &Schema) -> bool {
    source.fields().len() == output.fields().len()
        && source
            .fields()
            .iter()
            .zip(output.fields())
            .all(|(source, output)| {
                source.name() == output.name()
                    && source.data_type().equals_datatype(output.data_type())
            })
}

pub(super) fn compare_schemas(source: &Schema, output: &Schema) -> Vec<ConversionLoss> {
    let mut losses = Vec::new();
    for field in source.fields() {
        let Ok(converted) = output.field_with_name(field.name()) else {
            losses.push(ConversionLoss {
                kind: LossKind::ColumnMissing,
                column: Some(field.name().clone()),
                detail: "the column is not present in the output".to_owned(),
            });
            continue;
        };
        compare_field(field, converted, &mut losses);
    }
    for (key, detail) in metadata_changes(source.metadata(), output.metadata()) {
        losses.push(ConversionLoss {
            kind: LossKind::SchemaMetadataChanged,
            column: None,
            detail: format!("schema metadata `{key}` {detail}"),
        });
    }
    losses
}

fn compare_field(source: &Field, output: &Field, losses: &mut Vec<ConversionLoss>) {
    let column = Some(source.name().clone());
    if source.data_type() != output.data_type() {
        let kind = if source.data_type().equals_datatype(output.data_type()) {
            LossKind::NestedFieldChanged
        } else {
            LossKind::TypeChanged
        };
        losses.push(ConversionLoss {
            kind,
            column: column.clone(),
            detail: format!("{} became {}", source.data_type(), output.data_type()),
        });
    }
    if source.is_nullable() != output.is_nullable() {
        losses.push(ConversionLoss {
            kind: LossKind::NullabilityChanged,
            column: column.clone(),
            detail: format!(
                "nullable {} became nullable {}",
                source.is_nullable(),
                output.is_nullable()
            ),
        });
    }
    for (key, detail) in metadata_changes(source.metadata(), output.metadata()) {
        losses.push(ConversionLoss {
            kind: LossKind::FieldMetadataChanged,
            column: column.clone(),
            detail: format!("field metadata `{key}` {detail}"),
        });
    }
}

/// Keys present in `source` that the output dropped or changed. Keys a writer
/// added are not losses and are ignored.
fn metadata_changes(
    source: &HashMap<String, String>,
    output: &HashMap<String, String>,
) -> Vec<(String, &'static str)> {
    let mut changes = source
        .iter()
        .filter_map(|(key, value)| match output.get(key) {
            None => Some((key.clone(), "was dropped")),
            Some(converted) if converted != value => Some((key.clone(), "changed value")),
            Some(_) => None,
        })
        .collect::<Vec<_>>();
    changes.sort();
    changes
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use arrow_schema::{DataType, Field, Schema};

    use super::{LossKind, compare_schemas, physical_types_match};

    fn kinds(source: &Schema, output: &Schema) -> Vec<(LossKind, Option<String>)> {
        compare_schemas(source, output)
            .into_iter()
            .map(|loss| (loss.kind, loss.column))
            .collect()
    }

    #[test]
    fn every_kind_of_schema_change_is_reported() {
        let item = |nullable| Arc::new(Field::new("item", DataType::Float32, nullable));
        let source = Schema::new(vec![
            Field::new("id", DataType::Int32, false),
            Field::new("text", DataType::Utf8, true)
                .with_metadata(HashMap::from([("note".to_owned(), "a".to_owned())])),
            Field::new("vector", DataType::FixedSizeList(item(true), 2), true),
            Field::new("gone", DataType::Int64, true),
        ])
        .with_metadata(HashMap::from([("owner".to_owned(), "x".to_owned())]));
        let output = Schema::new(vec![
            Field::new("id", DataType::Int32, true),
            Field::new("text", DataType::LargeUtf8, true)
                .with_metadata(HashMap::from([("note".to_owned(), "b".to_owned())])),
            Field::new(
                "vector",
                DataType::FixedSizeList(
                    Arc::new(Field::new("element", DataType::Float32, true)),
                    2,
                ),
                true,
            ),
        ])
        .with_metadata(HashMap::from([("added".to_owned(), "y".to_owned())]));
        assert_eq!(
            kinds(&source, &output),
            vec![
                (LossKind::NullabilityChanged, Some("id".to_owned())),
                (LossKind::TypeChanged, Some("text".to_owned())),
                (LossKind::FieldMetadataChanged, Some("text".to_owned())),
                (LossKind::NestedFieldChanged, Some("vector".to_owned())),
                (LossKind::ColumnMissing, Some("gone".to_owned())),
                (LossKind::SchemaMetadataChanged, None),
            ]
        );
        assert!(!physical_types_match(&source, &output));
        assert!(kinds(&source, &source).is_empty());
        assert!(physical_types_match(&source, &source));
        let renamed_nested = Schema::new(vec![Field::new(
            "vector",
            DataType::FixedSizeList(Arc::new(Field::new("element", DataType::Float32, true)), 2),
            true,
        )]);
        let original_nested = Schema::new(vec![Field::new(
            "vector",
            DataType::FixedSizeList(item(true), 2),
            true,
        )]);
        assert!(physical_types_match(&original_nested, &renamed_nested));
    }
}
