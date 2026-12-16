//! Schema evolution: add, drop, rename, cast, and nullability changes (spec DATA).
//!
//! Each change goes through the normal preview → approve → commit path, is gated by the
//! `SchemaEvolution` capability, and commits through Lance's own schema evolution operations.

use std::collections::BTreeSet;
use std::sync::Arc;

use arrow_array::{ArrayRef, RecordBatch, new_null_array};
use arrow_schema::{DataType, Field, Schema as ArrowSchema};
use lance::Dataset;
use lance::dataset::{ColumnAlteration, NewColumnTransform};
use tokio_util::sync::CancellationToken;

use super::{
    MutationOutcome, MutationSamples, MutationWarning, PreviewData, evaluate_preview_batches,
    read_sample, validate_stable_expression,
};
use crate::error::{LanceError, Result};
use crate::model::MAX_SQL_BYTES;
use crate::stream::cancellable;

pub const MAX_SCHEMA_CHANGES: usize = 64;

/// How a new column is filled for existing rows.
#[derive(Debug, Clone, PartialEq)]
pub enum NewColumnValue {
    /// Every existing row gets null. The new column is nullable.
    AllNulls { data_type: DataType },
    /// An immutable SQL expression over existing columns, evaluated for every row.
    SqlExpression { expression: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewColumn {
    pub name: String,
    pub value: NewColumnValue,
}

impl NewColumn {
    pub fn nulls(name: impl Into<String>, data_type: DataType) -> Self {
        Self {
            name: name.into(),
            value: NewColumnValue::AllNulls { data_type },
        }
    }

    pub fn expression(name: impl Into<String>, expression: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: NewColumnValue::SqlExpression {
                expression: expression.into(),
            },
        }
    }
}

/// A change to one existing top-level column. At least one field must be set.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ColumnChange {
    pub column: String,
    pub rename: Option<String>,
    pub cast_to: Option<DataType>,
    pub nullable: Option<bool>,
}

impl ColumnChange {
    pub fn rename(column: impl Into<String>, new_name: impl Into<String>) -> Self {
        Self {
            column: column.into(),
            rename: Some(new_name.into()),
            ..Self::default()
        }
    }

    pub fn cast(column: impl Into<String>, data_type: DataType) -> Self {
        Self {
            column: column.into(),
            cast_to: Some(data_type),
            ..Self::default()
        }
    }
}

pub(super) fn validate_add_shape(columns: &[NewColumn]) -> Result<()> {
    bounded("columns", columns.len())?;
    let computed = columns
        .iter()
        .filter(|column| matches!(column.value, NewColumnValue::SqlExpression { .. }))
        .count();
    if computed != 0 && computed != columns.len() {
        return Err(LanceError::invalid_input(
            "columns",
            "Lance commits null columns and computed columns separately; add each kind in its own operation so one approval is one version",
        ));
    }
    let mut names = BTreeSet::new();
    for column in columns {
        validate_column_name("columns", &column.name)?;
        if !names.insert(column.name.as_str()) {
            return Err(LanceError::invalid_input(
                "columns",
                format!("column `{}` is listed twice", column.name),
            ));
        }
        if let NewColumnValue::SqlExpression { expression } = &column.value
            && (expression.trim().is_empty()
                || expression.len() > MAX_SQL_BYTES
                || expression.contains('\0'))
        {
            return Err(LanceError::invalid_input(
                "columns",
                "column expressions must be nonempty, bounded, and NUL-free",
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_drop_shape(columns: &[String]) -> Result<()> {
    bounded("columns", columns.len())?;
    let mut names = BTreeSet::new();
    for column in columns {
        validate_column_name("columns", column)?;
        if !names.insert(column.as_str()) {
            return Err(LanceError::invalid_input(
                "columns",
                format!("column `{column}` is listed twice"),
            ));
        }
    }
    Ok(())
}

pub(super) fn validate_alter_shape(changes: &[ColumnChange]) -> Result<()> {
    bounded("changes", changes.len())?;
    let mut sources = BTreeSet::new();
    for change in changes {
        validate_column_name("changes", &change.column)?;
        if let Some(rename) = &change.rename {
            validate_column_name("changes", rename)?;
        }
        if change.rename.is_none() && change.cast_to.is_none() && change.nullable.is_none() {
            return Err(LanceError::invalid_input(
                "changes",
                format!("the change to `{}` does not alter anything", change.column),
            ));
        }
        if !sources.insert(change.column.as_str()) {
            return Err(LanceError::invalid_input(
                "changes",
                format!("column `{}` is changed twice", change.column),
            ));
        }
    }
    Ok(())
}

pub(super) async fn preview_add(
    dataset: &Dataset,
    columns: &[NewColumn],
    sample_limit: usize,
    cancellation: &CancellationToken,
) -> Result<PreviewData> {
    let schema = ArrowSchema::from(dataset.schema());
    for column in columns {
        if schema.field_with_name(&column.name).is_ok() {
            return Err(LanceError::invalid_input(
                "columns",
                format!("column `{}` already exists", column.name),
            ));
        }
        if let NewColumnValue::SqlExpression { expression } = &column.value {
            validate_stable_expression(&schema, expression, "columns")?;
        }
    }
    let before = read_sample(dataset, None, sample_limit, cancellation).await?;
    let after = add_samples(&before, columns, cancellation).await?;
    let rows = row_count(dataset, cancellation).await?;
    let mut warnings = Vec::new();
    if columns
        .iter()
        .any(|column| matches!(column.value, NewColumnValue::SqlExpression { .. }))
    {
        warnings.push(MutationWarning::BackfillWritesEveryRow);
    }
    Ok(PreviewData::new(rows, before, after, sample_limit).with_warnings(warnings))
}

pub(super) async fn preview_drop(
    dataset: &Dataset,
    columns: &[String],
    indexed: &[(String, Vec<String>)],
    sample_limit: usize,
    cancellation: &CancellationToken,
) -> Result<PreviewData> {
    let names = columns.iter().map(String::as_str).collect::<Vec<_>>();
    dataset
        .plan_drop_columns(&names)
        .map_err(LanceError::lance("validate dropped columns"))?;
    let before = read_sample(dataset, None, sample_limit, cancellation).await?;
    let after = before
        .iter()
        .map(|batch| project_without(batch, columns))
        .collect::<Result<Vec<_>>>()?;
    let rows = row_count(dataset, cancellation).await?;
    let mut warnings = vec![MutationWarning::DroppedDataRetainedUntilCleanup {
        columns: columns.to_vec(),
    }];
    warnings.extend(index_warnings(indexed, columns));
    Ok(PreviewData::new(rows, before, after, sample_limit).with_warnings(warnings))
}

pub(super) async fn preview_alter(
    dataset: &Dataset,
    table: &str,
    changes: &[ColumnChange],
    indexed: &[(String, Vec<String>)],
    sample_limit: usize,
    cancellation: &CancellationToken,
) -> Result<PreviewData> {
    let schema = ArrowSchema::from(dataset.schema());
    let mut resulting = schema
        .fields()
        .iter()
        .map(|field| field.name().clone())
        .collect::<BTreeSet<_>>();
    let mut warnings = Vec::new();
    for change in changes {
        let field =
            schema
                .field_with_name(&change.column)
                .map_err(|_| LanceError::UnknownColumn {
                    table: table.to_owned(),
                    column: change.column.clone(),
                })?;
        if let Some(target) = &change.cast_to
            && target != field.data_type()
        {
            if !arrow::compute::can_cast_types(field.data_type(), target)
                || !same_type_family(field.data_type(), target)
            {
                return Err(LanceError::invalid_input(
                    "changes",
                    format!(
                        "Lance cannot cast column `{}` from {} to {target}; only casts within one type family (integers, floats, temporal, strings, binary, decimals, lists of those) are supported",
                        change.column,
                        field.data_type()
                    ),
                ));
            }
            let indices = indexed
                .iter()
                .filter(|(_, columns)| columns.contains(&change.column))
                .map(|(name, _)| name.clone())
                .collect::<Vec<_>>();
            if !indices.is_empty() {
                return Err(LanceError::invalid_input(
                    "changes",
                    format!(
                        "column `{}` has indices [{}]; drop them before changing its type and rebuild them afterwards",
                        change.column,
                        indices.join(", ")
                    ),
                ));
            }
            warnings.push(MutationWarning::ColumnRewritten {
                column: change.column.clone(),
            });
        }
        if change.nullable == Some(false) && field.is_nullable() {
            let nulls = cancellable(
                async {
                    dataset
                        .count_rows(Some(format!("{} IS NULL", quote(&change.column))))
                        .await
                        .map_err(LanceError::lance("count nulls before NOT NULL change"))
                },
                cancellation,
            )
            .await?;
            if nulls != 0 {
                return Err(LanceError::invalid_input(
                    "changes",
                    format!(
                        "column `{}` has {nulls} null values and cannot become NOT NULL",
                        change.column
                    ),
                ));
            }
        }
        if let Some(rename) = &change.rename {
            resulting.remove(&change.column);
            if !resulting.insert(rename.clone()) {
                return Err(LanceError::invalid_input(
                    "changes",
                    format!(
                        "renaming `{}` to `{rename}` collides with a column",
                        change.column
                    ),
                ));
            }
        }
    }
    let before = read_sample(dataset, None, sample_limit, cancellation).await?;
    let after = before
        .iter()
        .map(|batch| alter_batch(batch, changes))
        .collect::<Result<Vec<_>>>()?;
    let rows = row_count(dataset, cancellation).await?;
    Ok(PreviewData::new(rows, before, after, sample_limit).with_warnings(warnings))
}

pub(super) async fn execute_add(
    dataset: &Dataset,
    columns: &[NewColumn],
    cancellation: &CancellationToken,
) -> Result<(Dataset, MutationOutcome)> {
    let expressions = columns
        .iter()
        .filter_map(|column| match &column.value {
            NewColumnValue::SqlExpression { expression } => {
                Some((column.name.clone(), expression.clone()))
            }
            NewColumnValue::AllNulls { .. } => None,
        })
        .collect::<Vec<_>>();
    let nulls = columns
        .iter()
        .filter_map(|column| match &column.value {
            NewColumnValue::AllNulls { data_type } => {
                Some(Field::new(column.name.clone(), data_type.clone(), true))
            }
            NewColumnValue::SqlExpression { .. } => None,
        })
        .collect::<Vec<_>>();
    let transform = if nulls.is_empty() {
        NewColumnTransform::SqlExpressions(expressions)
    } else {
        NewColumnTransform::AllNulls(Arc::new(ArrowSchema::new(nulls)))
    };
    let mut working = dataset.clone();
    cancellable(
        async {
            working
                .add_columns(transform, None, None)
                .await
                .map_err(LanceError::lance("add columns"))
        },
        cancellation,
    )
    .await?;
    Ok((working, MutationOutcome::Committed))
}

pub(super) async fn execute_drop(
    dataset: &Dataset,
    columns: &[String],
    cancellation: &CancellationToken,
) -> Result<(Dataset, MutationOutcome)> {
    let mut working = dataset.clone();
    let names = columns.iter().map(String::as_str).collect::<Vec<_>>();
    cancellable(
        async {
            working
                .drop_columns(&names)
                .await
                .map_err(LanceError::lance("drop columns"))
        },
        cancellation,
    )
    .await?;
    Ok((working, MutationOutcome::Committed))
}

pub(super) async fn execute_alter(
    dataset: &Dataset,
    changes: &[ColumnChange],
    cancellation: &CancellationToken,
) -> Result<(Dataset, MutationOutcome)> {
    let alterations = changes
        .iter()
        .map(|change| ColumnAlteration {
            path: change.column.clone(),
            rename: change.rename.clone(),
            nullable: change.nullable,
            data_type: change.cast_to.clone(),
        })
        .collect::<Vec<_>>();
    let mut working = dataset.clone();
    cancellable(
        async {
            working
                .alter_columns(&alterations)
                .await
                .map_err(LanceError::lance("alter columns"))
        },
        cancellation,
    )
    .await?;
    Ok((working, MutationOutcome::Committed))
}

pub(super) async fn row_count(dataset: &Dataset, cancellation: &CancellationToken) -> Result<u64> {
    let rows = cancellable(
        async {
            dataset
                .count_rows(None)
                .await
                .map_err(LanceError::lance("count rows for schema preview"))
        },
        cancellation,
    )
    .await?;
    Ok(rows as u64)
}

fn index_warnings(
    indexed: &[(String, Vec<String>)],
    affected: &[String],
) -> impl Iterator<Item = MutationWarning> {
    let mut warnings = Vec::new();
    for column in affected {
        let indices = indexed
            .iter()
            .filter(|(_, columns)| columns.iter().any(|indexed| indexed == column))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        if !indices.is_empty() {
            warnings.push(MutationWarning::IndicesInvalidated {
                column: column.clone(),
                indices,
            });
        }
    }
    warnings.into_iter()
}

async fn add_samples(
    before: &[RecordBatch],
    columns: &[NewColumn],
    cancellation: &CancellationToken,
) -> Result<Vec<RecordBatch>> {
    if before.is_empty() {
        return Ok(Vec::new());
    }
    let expressions = columns
        .iter()
        .filter_map(|column| match &column.value {
            NewColumnValue::SqlExpression { expression } => {
                Some((column.name.clone(), expression.clone()))
            }
            NewColumnValue::AllNulls { .. } => None,
        })
        .collect::<Vec<_>>();
    let evaluated = if expressions.is_empty() {
        before.to_vec()
    } else {
        evaluate_preview_batches(
            before.to_vec(),
            "schema_preview",
            |schema, dataframe| {
                let mut selected = schema
                    .fields()
                    .iter()
                    .map(|field| {
                        datafusion::logical_expr::Expr::Column(
                            datafusion::common::Column::new_unqualified(field.name()),
                        )
                    })
                    .collect::<Vec<_>>();
                for (name, expression) in &expressions {
                    selected.push(
                        dataframe
                            .parse_sql_expr(expression)
                            .map_err(LanceError::datafusion(
                                "parse add-column preview expression",
                            ))?
                            .alias(name),
                    );
                }
                Ok(selected)
            },
            cancellation,
        )
        .await?
    };
    let has_null_columns = columns
        .iter()
        .any(|column| matches!(column.value, NewColumnValue::AllNulls { .. }));
    if !has_null_columns {
        return Ok(evaluated);
    }
    let mut after = Vec::with_capacity(evaluated.len());
    for batch in evaluated {
        let mut fields = batch.schema().fields().to_vec();
        let mut arrays = batch.columns().to_vec();
        for column in columns {
            if let NewColumnValue::AllNulls { data_type } = &column.value {
                fields.push(Arc::new(Field::new(
                    column.name.clone(),
                    data_type.clone(),
                    true,
                )));
                arrays.push(new_null_array(data_type, batch.num_rows()));
            }
        }
        after.push(
            RecordBatch::try_new(Arc::new(ArrowSchema::new(fields)), arrays)
                .map_err(LanceError::arrow("build add-column preview"))?,
        );
    }
    Ok(after)
}

fn project_without(batch: &RecordBatch, dropped: &[String]) -> Result<RecordBatch> {
    let indices = batch
        .schema()
        .fields()
        .iter()
        .enumerate()
        .filter(|(_, field)| !dropped.iter().any(|name| name == field.name()))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    batch
        .project(&indices)
        .map_err(LanceError::arrow("project drop-column preview"))
}

fn alter_batch(batch: &RecordBatch, changes: &[ColumnChange]) -> Result<RecordBatch> {
    let schema = batch.schema();
    let mut fields = Vec::with_capacity(schema.fields().len());
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
    for (field, array) in schema.fields().iter().zip(batch.columns()) {
        let Some(change) = changes.iter().find(|change| &change.column == field.name()) else {
            fields.push(field.clone());
            arrays.push(array.clone());
            continue;
        };
        let data_type = change
            .cast_to
            .clone()
            .unwrap_or_else(|| field.data_type().clone());
        let array = if &data_type == field.data_type() {
            array.clone()
        } else {
            arrow::compute::cast(array, &data_type)
                .map_err(LanceError::arrow("cast column preview"))?
        };
        let name = change
            .rename
            .clone()
            .unwrap_or_else(|| field.name().clone());
        let nullable = change.nullable.unwrap_or(field.is_nullable());
        fields.push(Arc::new(
            Field::new(name, data_type, nullable).with_metadata(field.metadata().clone()),
        ));
        arrays.push(array);
    }
    RecordBatch::try_new(Arc::new(ArrowSchema::new(fields)), arrays)
        .map_err(LanceError::arrow("build alter-column preview"))
}

/// Mirrors Lance 15's alter-column rule: a cast stays within one type family. Dictionary
/// targets are refused here because support depends on the dataset's file format version.
fn same_type_family(from: &DataType, to: &DataType) -> bool {
    match (from, to) {
        (_, DataType::Dictionary(..)) => false,
        (DataType::Dictionary(_, value), _) => same_type_family(value, to),
        (from, to) if from.is_integer() => to.is_integer(),
        (from, to) if from.is_floating() => to.is_floating(),
        (from, to) if from.is_temporal() => to.is_temporal(),
        (DataType::Boolean, to) => matches!(to, DataType::Boolean),
        (DataType::Utf8 | DataType::LargeUtf8, to) => {
            matches!(to, DataType::Utf8 | DataType::LargeUtf8)
        }
        (DataType::Binary | DataType::LargeBinary, to) => {
            matches!(to, DataType::Binary | DataType::LargeBinary)
        }
        (DataType::Decimal128(..) | DataType::Decimal256(..), to) => {
            matches!(to, DataType::Decimal128(..) | DataType::Decimal256(..))
        }
        (
            DataType::List(from) | DataType::LargeList(from) | DataType::FixedSizeList(from, _),
            DataType::List(to) | DataType::LargeList(to) | DataType::FixedSizeList(to, _),
        ) => same_type_family(from.data_type(), to.data_type()),
        _ => false,
    }
}

fn bounded(parameter: &'static str, count: usize) -> Result<()> {
    if count == 0 || count > MAX_SCHEMA_CHANGES {
        return Err(LanceError::invalid_input(
            parameter,
            format!("schema changes require 1..={MAX_SCHEMA_CHANGES} entries"),
        ));
    }
    Ok(())
}

fn validate_column_name(parameter: &'static str, name: &str) -> Result<()> {
    if name.trim().is_empty() || name.trim() != name || name.contains(['.', '\0']) {
        return Err(LanceError::invalid_input(
            parameter,
            "column names must be nonempty, trimmed, top-level identifiers",
        ));
    }
    Ok(())
}

fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

impl PreviewData {
    fn new(
        affected_rows: u64,
        before: Vec<RecordBatch>,
        after: Vec<RecordBatch>,
        sample_limit: usize,
    ) -> Self {
        Self {
            affected_rows,
            samples: MutationSamples {
                before,
                after,
                truncated: affected_rows > sample_limit as u64,
            },
            warnings: Vec::new(),
            merge_counts: None,
        }
    }

    fn with_warnings(mut self, warnings: Vec<MutationWarning>) -> Self {
        self.warnings = warnings;
        self
    }
}
