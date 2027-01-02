//! A change in the words of the list.

use sqlly_diagram_introspection::design_diff::{SchemaChange, What};
use sqlly_diagram_model::Diagram;

use crate::localization::{format, text};

/// One change in words.
pub(super) fn describe(change: &SchemaChange) -> String {
    let only = |in_design: bool, name: &str, both: [&str; 2]| {
        format(if in_design { both[0] } else { both[1] }, &[("name", name)])
    };
    match &change.what {
        What::Table { in_design: true } => {
            text("workbench.schema_design.change.table_only_in_diagram")
        }
        What::Table { in_design: false } => {
            text("workbench.schema_design.change.table_only_in_database")
        }
        What::TableName { live, design } => format(
            "workbench.schema_design.change.table_name",
            &[("diagram", design), ("database", live)],
        ),
        What::Column {
            in_design, name, ..
        } => only(
            *in_design,
            name,
            [
                "workbench.schema_design.change.column_only_in_diagram",
                "workbench.schema_design.change.column_only_in_database",
            ],
        ),
        What::ColumnName { live, design, .. } => format(
            "workbench.schema_design.change.column_name",
            &[("diagram", design), ("database", live)],
        ),
        What::ColumnType { live, design, .. } => format(
            "workbench.schema_design.change.column_type",
            &[("diagram", design), ("database", live)],
        ),
        What::ColumnNull {
            design_nullable: true,
            ..
        } => text("workbench.schema_design.change.null_only_in_diagram"),
        What::ColumnNull {
            design_nullable: false,
            ..
        } => text("workbench.schema_design.change.null_only_in_database"),
        What::ColumnDefault {
            design: Some(value),
            ..
        } => format(
            "workbench.schema_design.change.default_set",
            &[("value", value)],
        ),
        What::ColumnDefault { design: None, .. } => {
            text("workbench.schema_design.change.default_removed")
        }
        What::PrimaryKey { live, design } => format(
            "workbench.schema_design.change.primary_key",
            &[
                ("diagram", &design.join(", ")),
                ("database", &live.join(", ")),
            ],
        ),
        What::ForeignKey {
            in_design, label, ..
        } => only(
            *in_design,
            label,
            [
                "workbench.schema_design.change.foreign_key_only_in_diagram",
                "workbench.schema_design.change.foreign_key_only_in_database",
            ],
        ),
        What::ForeignKeyRules { label, .. } => format(
            "workbench.schema_design.change.foreign_key_rules",
            &[("name", label)],
        ),
        What::Index {
            in_design, name, ..
        } => only(
            *in_design,
            name,
            [
                "workbench.schema_design.change.index_set",
                "workbench.schema_design.change.index_removed",
            ],
        ),
        What::Unique {
            in_design, name, ..
        } => only(
            *in_design,
            name,
            [
                "workbench.schema_design.change.unique_set",
                "workbench.schema_design.change.unique_removed",
            ],
        ),
    }
}

/// The line above a change: its table, and its column when the text below
/// does not name one.
pub(super) fn heading(change: &SchemaChange, design: &Diagram) -> String {
    let column = match &change.what {
        What::ColumnType { column, .. }
        | What::ColumnNull { column, .. }
        | What::ColumnDefault { column, .. } => change
            .table
            .and_then(|id| design.entities.get(&id))
            .and_then(|table| table.column_data.get(column)),
        _ => None,
    };
    match column {
        Some(column) => std::format!("{}.{}", change.label, column.name),
        None => change.label.clone(),
    }
}
