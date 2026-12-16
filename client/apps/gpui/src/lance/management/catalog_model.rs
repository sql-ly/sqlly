//! Pure form logic for the Tables tab: the create-table schema editor and
//! the drop-table confirmation. Everything here is checked before any
//! catalog preview is requested, so a bad dimension or type never reaches
//! the engine.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_lance::ddl::{
    CatalogIntent, ColumnSpec, ColumnTypeSpec, MAX_METADATA_ENTRIES, VectorElementType,
};

const MAX_TABLE_COLUMNS: usize = 256;
const MAX_VECTOR_DIMENSIONS: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogFormError {
    TableNameRequired,
    TableNameInvalid,
    ColumnNameInvalid { line: usize },
    DuplicateColumn { column: String },
    UnknownType { line: usize, type_name: String },
    VectorDimensionsInvalid { line: usize },
    UnknownWord { line: usize, word: String },
    MetadataInvalid { line: usize },
    MetadataReserved { key: String },
    DuplicateMetadata { key: String },
    TooManyColumns,
    TooManyMetadataEntries,
    DropNameRequired,
    DropNameMismatch,
}

/// A parsed create-table form, ready to become a catalog intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableDraft {
    pub table: String,
    pub columns: Vec<ColumnSpec>,
    pub table_metadata: BTreeMap<String, String>,
}

impl TableDraft {
    pub fn intent(&self) -> CatalogIntent {
        CatalogIntent::CreateTable {
            table: self.table.clone(),
            columns: self.columns.clone(),
            table_metadata: self.table_metadata.clone(),
        }
    }

    /// An empty column list creates an empty-schema table.
    pub fn is_empty_schema(&self) -> bool {
        self.columns.is_empty()
    }
}

fn lines(input: &str) -> impl Iterator<Item = (usize, &str)> {
    input
        .lines()
        .enumerate()
        .map(|(index, line)| (index + 1, line.trim()))
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.contains(['.', '/', '\\', '\0', ',', '|', '='])
        && !name.chars().any(char::is_whitespace)
}

fn vector_element(name: &str) -> Option<VectorElementType> {
    Some(match name {
        "float16" | "f16" | "half" => VectorElementType::Float16,
        "float32" | "f32" | "float" => VectorElementType::Float32,
        "float64" | "f64" | "double" => VectorElementType::Float64,
        "uint8" | "u8" => VectorElementType::UInt8,
        "int8" | "i8" => VectorElementType::Int8,
        _ => return None,
    })
}

/// Parses a column type: a scalar name or `vector(N)` / `vector(N, element)`.
/// `None` for an unknown type; an error for a vector with a bad dimension.
fn parse_type(type_name: &str, line: usize) -> Result<ColumnTypeSpec, CatalogFormError> {
    let lower = type_name.to_ascii_lowercase();
    let unknown = || CatalogFormError::UnknownType {
        line,
        type_name: type_name.to_owned(),
    };
    if let Some(inner) = lower
        .strip_prefix("vector(")
        .and_then(|rest| rest.strip_suffix(')'))
    {
        let mut parts = inner.split(',').map(str::trim);
        let dimensions = parts
            .next()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|value| (1..=MAX_VECTOR_DIMENSIONS).contains(value))
            .ok_or(CatalogFormError::VectorDimensionsInvalid { line })?;
        let element = match parts.next() {
            None => VectorElementType::Float32,
            Some(name) => vector_element(name).ok_or_else(unknown)?,
        };
        if parts.next().is_some() {
            return Err(unknown());
        }
        return Ok(ColumnTypeSpec::FixedVector {
            dimensions,
            element,
        });
    }
    Ok(match lower.as_str() {
        "string" | "utf8" | "text" => ColumnTypeSpec::Utf8,
        "large_string" | "large_utf8" => ColumnTypeSpec::LargeUtf8,
        "int32" => ColumnTypeSpec::Int32,
        "int64" | "bigint" => ColumnTypeSpec::Int64,
        "float32" | "float" => ColumnTypeSpec::Float32,
        "float64" | "double" => ColumnTypeSpec::Float64,
        "bool" | "boolean" => ColumnTypeSpec::Boolean,
        "binary" | "bytes" => ColumnTypeSpec::Binary,
        "date" | "date32" => ColumnTypeSpec::Date32,
        "timestamp" => ColumnTypeSpec::TimestampMicrosUtc,
        _ => return Err(unknown()),
    })
}

/// `key=value` pairs separated by `;` (column metadata) or new lines
/// (table metadata). Keys starting with `lance` belong to the engine.
fn parse_pairs<'a>(
    pairs: impl Iterator<Item = (usize, &'a str)>,
    into: &mut BTreeMap<String, String>,
) -> Result<(), CatalogFormError> {
    for (line, pair) in pairs {
        let Some((key, value)) = pair.split_once('=') else {
            return Err(CatalogFormError::MetadataInvalid { line });
        };
        let (key, value) = (key.trim(), value.trim());
        if key.is_empty() || key.contains('\0') || value.contains('\0') {
            return Err(CatalogFormError::MetadataInvalid { line });
        }
        if key.to_ascii_lowercase().starts_with("lance") {
            return Err(CatalogFormError::MetadataReserved {
                key: key.to_owned(),
            });
        }
        if into.insert(key.to_owned(), value.to_owned()).is_some() {
            return Err(CatalogFormError::DuplicateMetadata {
                key: key.to_owned(),
            });
        }
        if into.len() > MAX_METADATA_ENTRIES {
            return Err(CatalogFormError::TooManyMetadataEntries);
        }
    }
    Ok(())
}

/// One column per line: `name type [required|nullable] [| key=value; …]`,
/// for example `embedding vector(768, float16) required | model=clip`.
/// Columns are nullable unless marked `required`. Blank lines and lines
/// starting with `#` are ignored; no lines at all is an empty schema.
pub fn parse_columns(input: &str) -> Result<Vec<ColumnSpec>, CatalogFormError> {
    let mut columns = Vec::new();
    let mut names = BTreeSet::new();
    for (line, text) in lines(input) {
        let (definition, metadata) = match text.split_once('|') {
            Some((definition, metadata)) => (definition.trim(), Some(metadata)),
            None => (text, None),
        };
        let mut words = definition.split_whitespace();
        let name = words.next().unwrap_or_default();
        if !valid_name(name) {
            return Err(CatalogFormError::ColumnNameInvalid { line });
        }
        // `vector(8, float16)` may contain a space after the comma.
        let mut type_name = words.next().unwrap_or_default().to_owned();
        while type_name.starts_with("vector(") && !type_name.ends_with(')') {
            match words.next() {
                Some(next) => type_name.push_str(next),
                None => break,
            }
        }
        if type_name.is_empty() {
            return Err(CatalogFormError::UnknownType {
                line,
                type_name: String::new(),
            });
        }
        let data_type = parse_type(&type_name, line)?;
        let mut nullable = None;
        for word in words {
            match word.to_ascii_lowercase().as_str() {
                "required" | "not_null" if nullable.is_none() => nullable = Some(false),
                "nullable" | "null" if nullable.is_none() => nullable = Some(true),
                _ => {
                    return Err(CatalogFormError::UnknownWord {
                        line,
                        word: word.to_owned(),
                    });
                }
            }
        }
        let mut column_metadata = BTreeMap::new();
        if let Some(metadata) = metadata {
            parse_pairs(
                metadata
                    .split(';')
                    .map(str::trim)
                    .filter(|pair| !pair.is_empty())
                    .map(|pair| (line, pair)),
                &mut column_metadata,
            )?;
        }
        if !names.insert(name.to_owned()) {
            return Err(CatalogFormError::DuplicateColumn {
                column: name.to_owned(),
            });
        }
        columns.push(
            ColumnSpec::new(name, data_type, nullable.unwrap_or(true))
                .with_metadata(column_metadata),
        );
        if columns.len() > MAX_TABLE_COLUMNS {
            return Err(CatalogFormError::TooManyColumns);
        }
    }
    Ok(columns)
}

/// One `key=value` per line.
pub fn parse_table_metadata(input: &str) -> Result<BTreeMap<String, String>, CatalogFormError> {
    let mut metadata = BTreeMap::new();
    parse_pairs(lines(input), &mut metadata)?;
    Ok(metadata)
}

pub fn table_draft(
    table: &str,
    columns: &str,
    metadata: &str,
) -> Result<TableDraft, CatalogFormError> {
    let table = table.trim();
    if table.is_empty() {
        return Err(CatalogFormError::TableNameRequired);
    }
    if !valid_name(table) {
        return Err(CatalogFormError::TableNameInvalid);
    }
    Ok(TableDraft {
        table: table.to_owned(),
        columns: parse_columns(columns)?,
        table_metadata: parse_table_metadata(metadata)?,
    })
}

/// The typed name a drop needs: exactly the table's name.
pub fn check_drop_name(typed: &str, table: &str) -> Result<(), CatalogFormError> {
    let typed = typed.trim();
    if typed.is_empty() {
        return Err(CatalogFormError::DropNameRequired);
    }
    if typed != table {
        return Err(CatalogFormError::DropNameMismatch);
    }
    Ok(())
}

/// The type shown for a parsed column in the review grid.
pub fn type_label(data_type: &ColumnTypeSpec) -> String {
    match data_type {
        ColumnTypeSpec::FixedVector {
            dimensions,
            element,
        } => format!("vector({dimensions}, {element:?})").to_ascii_lowercase(),
        ColumnTypeSpec::FixedFloat32Vector { dimensions } => format!("vector({dimensions})"),
        other => data_type_name(other).to_owned(),
    }
}

fn data_type_name(data_type: &ColumnTypeSpec) -> &'static str {
    match data_type {
        ColumnTypeSpec::Utf8 => "string",
        ColumnTypeSpec::LargeUtf8 => "large_string",
        ColumnTypeSpec::Int32 => "int32",
        ColumnTypeSpec::Int64 => "int64",
        ColumnTypeSpec::Float32 => "float32",
        ColumnTypeSpec::Float64 => "float64",
        ColumnTypeSpec::Boolean => "bool",
        ColumnTypeSpec::Binary => "binary",
        ColumnTypeSpec::Date32 => "date",
        ColumnTypeSpec::TimestampMicrosUtc => "timestamp",
        ColumnTypeSpec::FixedFloat32Vector { .. } | ColumnTypeSpec::FixedVector { .. } => "vector",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_parse_types_vectors_nullability_and_metadata() {
        let columns = parse_columns(
            "# comment\n\
             id int64 required\n\
             title string\n\
             embedding vector(768, float16) required | model=clip; source = photos\n\
             thumb vector(4)\n\
             taken date nullable\n",
        )
        .unwrap();
        assert_eq!(columns.len(), 5);
        assert_eq!(columns[0].data_type, ColumnTypeSpec::Int64);
        assert!(!columns[0].nullable);
        assert!(columns[1].nullable);
        assert_eq!(
            columns[2].data_type,
            ColumnTypeSpec::FixedVector {
                dimensions: 768,
                element: VectorElementType::Float16
            }
        );
        assert_eq!(
            columns[2].metadata,
            BTreeMap::from([
                ("model".to_owned(), "clip".to_owned()),
                ("source".to_owned(), "photos".to_owned()),
            ])
        );
        assert_eq!(
            columns[3].data_type,
            ColumnTypeSpec::FixedVector {
                dimensions: 4,
                element: VectorElementType::Float32
            }
        );
        assert_eq!(columns[4].data_type, ColumnTypeSpec::Date32);
        assert_eq!(type_label(&columns[2].data_type), "vector(768, float16)");
    }

    #[test]
    fn invalid_dimensions_types_and_names_fail_before_any_preview() {
        assert_eq!(
            parse_columns("v vector(0)"),
            Err(CatalogFormError::VectorDimensionsInvalid { line: 1 })
        );
        assert_eq!(
            parse_columns("v vector(70000)"),
            Err(CatalogFormError::VectorDimensionsInvalid { line: 1 })
        );
        assert!(matches!(
            parse_columns("v vector(4, complex64)"),
            Err(CatalogFormError::UnknownType { line: 1, .. })
        ));
        assert!(matches!(
            parse_columns("a int64\nb decimal"),
            Err(CatalogFormError::UnknownType { line: 2, .. })
        ));
        assert!(matches!(
            parse_columns("a int64 unique"),
            Err(CatalogFormError::UnknownWord { line: 1, .. })
        ));
        assert_eq!(
            parse_columns("a.b int64"),
            Err(CatalogFormError::ColumnNameInvalid { line: 1 })
        );
        assert_eq!(
            parse_columns("a int64\na string"),
            Err(CatalogFormError::DuplicateColumn { column: "a".into() })
        );
        assert_eq!(
            parse_columns("a int64 | lance-encoding:compression=zstd"),
            Err(CatalogFormError::MetadataReserved {
                key: "lance-encoding:compression".into()
            })
        );
        assert_eq!(
            parse_columns("a int64 | novalue"),
            Err(CatalogFormError::MetadataInvalid { line: 1 })
        );
    }

    #[test]
    fn drafts_need_a_plain_name_and_allow_an_empty_schema() {
        assert_eq!(
            table_draft(" ", "", ""),
            Err(CatalogFormError::TableNameRequired)
        );
        assert_eq!(
            table_draft("a/b", "", ""),
            Err(CatalogFormError::TableNameInvalid)
        );
        let draft = table_draft("docs", "", "owner=search\n\nteam = ml").unwrap();
        assert!(draft.is_empty_schema());
        assert_eq!(draft.table_metadata.len(), 2);
        let CatalogIntent::CreateTable {
            table,
            columns,
            table_metadata,
        } = draft.intent()
        else {
            panic!("create intent expected");
        };
        assert_eq!(table, "docs");
        assert!(columns.is_empty());
        assert_eq!(table_metadata["team"], "ml");
        assert_eq!(
            parse_table_metadata("a=1\na=2"),
            Err(CatalogFormError::DuplicateMetadata { key: "a".into() })
        );
    }

    #[test]
    fn drop_needs_the_exact_table_name() {
        assert_eq!(
            check_drop_name("", "items"),
            Err(CatalogFormError::DropNameRequired)
        );
        assert_eq!(
            check_drop_name("Items", "items"),
            Err(CatalogFormError::DropNameMismatch)
        );
        assert_eq!(check_drop_name(" items ", "items"), Ok(()));
    }
}
