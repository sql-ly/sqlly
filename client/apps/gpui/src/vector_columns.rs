//! `vector` results: recognising the columns, describing a value and writing
//! it as a JSON array.
//!
//! SQL Server and Fabric send a `vector` as the text of a JSON array in a
//! `varchar(max)` column to drivers that do not ask for the binary form, so
//! the wire type cannot tell an embedding from other text. The loaded schema
//! can, through the table column each result column comes from.
//! <https://learn.microsoft.com/en-us/sql/t-sql/data-types/vector-data-type>

use sqlly_core::{CellValue, ResultColumn};
use sqlly_intel::fabric_tsql::FabricSurface;
use sqlly_lang::sqlmodel::{Dialect, ModelSnapshot, ObjectRef, SqlName};

/// Whether a type name is a vector type (`vector`, `vector(1536)`,
/// `VECTOR(3, float16)`).
pub(crate) fn is_vector_type(data_type: &str) -> bool {
    let name = data_type.split('(').next().unwrap_or_default().trim();
    name.eq_ignore_ascii_case("vector")
}

fn may_hold_vector(data_type: &str) -> bool {
    let name = data_type.split('(').next().unwrap_or_default().trim();
    name.eq_ignore_ascii_case("varchar") || name.eq_ignore_ascii_case("nvarchar")
}

/// Give result columns that come straight from a `vector` table column their
/// real type. Columns without a certain source keep the type the server sent.
pub(crate) fn tag_vector_columns(
    columns: &mut [ResultColumn],
    sql: Option<&str>,
    model: &ModelSnapshot,
) {
    if model.is_empty() || !columns.iter().any(|c| may_hold_vector(&c.data_type)) {
        return;
    }
    let sources = crate::grid_bridge::column_sources(columns, sql);
    for (column, source) in columns.iter_mut().zip(sources) {
        if let Some(source) = source
            && may_hold_vector(&column.data_type)
            && let Some(native) = schema_type(model, &source.table, &source.column)
            && is_vector_type(&native)
        {
            column.data_type = native;
        }
    }
}

fn schema_type(model: &ModelSnapshot, table: &[String], column: &str) -> Option<String> {
    let name = |part: &String| SqlName::new(part.as_str(), Dialect::SqlServer, false);
    let (leaf, qualifiers) = table.split_last()?;
    let reference = ObjectRef {
        catalog: None,
        namespace: qualifiers.last().map(name),
        name: name(leaf),
    };
    model
        .resolve(&reference, None, None)
        .into_iter()
        .find_map(|entry| {
            let found = entry
                .table()?
                .columns
                .iter()
                .find(|c| c.name.spelling().eq_ignore_ascii_case(column))?;
            Some(found.ty.as_ref()?.native.clone())
        })
}

/// The numbers of a vector value, or `None` when the text is not a plain
/// array of numbers (a cut-off preview, for one).
fn parse_vector(text: &str) -> Option<Vec<f64>> {
    let text = text.trim();
    if !text.starts_with('[') {
        return None;
    }
    serde_json::from_str::<Vec<f64>>(text).ok()
}

/// `text` when it can stand in JSON output as an array of numbers.
pub(crate) fn json_vector(text: &str) -> Option<&str> {
    parse_vector(text).map(|_| text.trim())
}

/// What Cell Details adds under a value.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ValueNote {
    Vector {
        dimensions: usize,
        norm: f64,
    },
    /// Text that fills the 8 KB a SQL analytics endpoint gives a lakehouse
    /// string, so the end may be missing.
    /// <https://learn.microsoft.com/en-us/fabric/data-warehouse/data-types>
    MayBeCut,
}

impl ValueNote {
    pub(crate) fn text(&self) -> String {
        match self {
            Self::Vector { dimensions, norm } => crate::localization::format(
                "results.value_note.vector",
                &[
                    ("dimensions", &dimensions.to_string()),
                    ("norm", &format!("{norm:.4}")),
                ],
            ),
            Self::MayBeCut => crate::localization::text("results.value_note.may_be_cut"),
        }
    }
}

pub(crate) fn value_note(
    data_type: &str,
    value: &CellValue,
    surface: Option<FabricSurface>,
) -> Option<ValueNote> {
    /// Bytes in a `varchar(8000)`.
    const ENDPOINT_STRING_BYTES: usize = 8000;
    /// A cut never splits a character, so up to three bytes may be unused.
    const PARTIAL_CHARACTER: usize = 3;

    let CellValue::String(text) = value else {
        return None;
    };
    if is_vector_type(data_type) {
        let numbers = parse_vector(text)?;
        return Some(ValueNote::Vector {
            dimensions: numbers.len(),
            norm: numbers.iter().map(|n| n * n).sum::<f64>().sqrt(),
        });
    }
    let full = ENDPOINT_STRING_BYTES - PARTIAL_CHARACTER..=ENDPOINT_STRING_BYTES;
    (surface == Some(FabricSurface::SqlAnalyticsEndpoint) && full.contains(&text.len()))
        .then_some(ValueNote::MayBeCut)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(s: &str) -> CellValue {
        CellValue::String(s.into())
    }

    #[test]
    fn vector_type_names() {
        for yes in ["vector", "VECTOR(3)", "vector (3, float16)"] {
            assert!(is_vector_type(yes), "{yes}");
        }
        for no in ["varchar(max)", "tsvector", "vectors", ""] {
            assert!(!is_vector_type(no), "{no}");
        }
    }

    #[test]
    fn a_vector_value_shows_size_and_norm() {
        assert_eq!(
            value_note("vector(2)", &text("[3.0000000e+000, 4.0000000e+000]"), None),
            Some(ValueNote::Vector {
                dimensions: 2,
                norm: 5.0
            })
        );
        for other in ["[1, 2", "[\"a\"]", "3", ""] {
            assert_eq!(value_note("vector(2)", &text(other), None), None, "{other}");
        }
        assert_eq!(value_note("vector(2)", &CellValue::Null, None), None);
        // Text that only looks like a vector is left alone.
        assert_eq!(value_note("varchar(max)", &text("[3, 4]"), None), None);
    }

    #[test]
    fn full_endpoint_strings_may_be_cut() {
        let endpoint = Some(FabricSurface::SqlAnalyticsEndpoint);
        let full = text(&"a".repeat(8000));
        assert_eq!(
            value_note("varchar(8000)", &full, endpoint),
            Some(ValueNote::MayBeCut)
        );
        assert_eq!(
            value_note("varchar(8000)", &full, Some(FabricSurface::Warehouse)),
            None
        );
        let short = text(&"a".repeat(7000));
        assert_eq!(value_note("varchar(8000)", &short, endpoint), None);
    }

    #[test]
    fn json_output_takes_only_number_arrays() {
        assert_eq!(json_vector(" [1.5e-1, 2] "), Some("[1.5e-1, 2]"));
        assert_eq!(json_vector("[1, null]"), None);
        assert_eq!(json_vector("[NaN]"), None);
    }

    #[test]
    fn an_empty_schema_leaves_columns_alone() {
        let mut columns = vec![ResultColumn {
            name: "e".into(),
            data_type: "varchar(max)".into(),
            nullable: true,
        }];
        tag_vector_columns(
            &mut columns,
            Some("SELECT e FROM dbo.t"),
            &ModelSnapshot::empty(),
        );
        assert_eq!(columns[0].data_type, "varchar(max)");
    }
}
