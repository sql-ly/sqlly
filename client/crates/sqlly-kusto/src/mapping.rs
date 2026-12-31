//! Ingestion mappings: which part of a record fills which column.
//!
//! <https://learn.microsoft.com/kusto/management/mappings>

use serde_json::{Map, Value, json};

use crate::ingest_plan::{ColumnSpec, ScalarType};
use crate::text::{entity, string_literal};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MappingKind {
    #[default]
    Csv,
    Json,
    Avro,
    Parquet,
}

impl MappingKind {
    pub const ALL: [Self; 4] = [Self::Csv, Self::Json, Self::Avro, Self::Parquet];

    pub fn keyword(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
            Self::Avro => "avro",
            Self::Parquet => "parquet",
        }
    }

    /// The kind a file format uses. Delimited formats share the CSV kind.
    pub fn for_format(format: &str) -> Option<Self> {
        Some(match format.to_ascii_lowercase().as_str() {
            "csv" | "tsv" | "tsve" | "psv" | "scsv" | "sohsv" => Self::Csv,
            "json" | "multijson" | "singlejson" => Self::Json,
            "avro" | "apacheavro" => Self::Avro,
            "parquet" => Self::Parquet,
            _ => return None,
        })
    }

    fn allows(self, transform: Transform) -> bool {
        match (self, transform) {
            (Self::Csv, transform) => transform == Transform::SourceLocation,
            (_, Transform::BytesAsBase64) => self == Self::Avro,
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Transform {
    PropertyBagArrayToDictionary,
    SourceLocation,
    SourceLineNumber,
    DateTimeFromUnixSeconds,
    DateTimeFromUnixMilliseconds,
    DateTimeFromUnixMicroseconds,
    DateTimeFromUnixNanoseconds,
    DropMappedFields,
    BytesAsBase64,
}

impl Transform {
    pub const ALL: [Self; 9] = [
        Self::PropertyBagArrayToDictionary,
        Self::SourceLocation,
        Self::SourceLineNumber,
        Self::DateTimeFromUnixSeconds,
        Self::DateTimeFromUnixMilliseconds,
        Self::DateTimeFromUnixMicroseconds,
        Self::DateTimeFromUnixNanoseconds,
        Self::DropMappedFields,
        Self::BytesAsBase64,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::PropertyBagArrayToDictionary => "PropertyBagArrayToDictionary",
            Self::SourceLocation => "SourceLocation",
            Self::SourceLineNumber => "SourceLineNumber",
            Self::DateTimeFromUnixSeconds => "DateTimeFromUnixSeconds",
            Self::DateTimeFromUnixMilliseconds => "DateTimeFromUnixMilliseconds",
            Self::DateTimeFromUnixMicroseconds => "DateTimeFromUnixMicroseconds",
            Self::DateTimeFromUnixNanoseconds => "DateTimeFromUnixNanoseconds",
            Self::DropMappedFields => "DropMappedFields",
            Self::BytesAsBase64 => "BytesAsBase64",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|t| t.name().eq_ignore_ascii_case(name))
    }

    /// Whether the value comes from the load itself, not from the record.
    fn needs_no_source(self) -> bool {
        matches!(self, Self::SourceLocation | Self::SourceLineNumber)
    }

    fn makes_datetime(self) -> bool {
        self.name().starts_with("DateTimeFrom")
    }
}

/// One column's entry. `from` is a position (from 0) for CSV, a path for the
/// others.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Entry {
    pub column: String,
    pub ty: Option<ScalarType>,
    pub from: String,
    pub constant: Option<String>,
    pub transform: Option<Transform>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MappingIssue {
    Empty,
    NoColumn {
        entry: usize,
    },
    RepeatedColumn {
        column: String,
    },
    /// Neither a source, a constant nor a transform that needs neither.
    NoSource {
        column: String,
    },
    BadPosition {
        column: String,
    },
    BadPath {
        column: String,
    },
    /// The path names a JSON field with `]` in it. Kusto has no way to write
    /// one, and a load with such a path adds no rows and reports no error.
    /// Parquet files take the same path.
    UnreachableField {
        column: String,
    },
    ConstantAndSource {
        column: String,
    },
    TransformNotAllowed {
        column: String,
        transform: Transform,
    },
    /// A Unix-time transform into a column that is not a datetime.
    TransformNeedsDatetime {
        column: String,
    },
    /// The table has no such column; ingestion would fail.
    UnknownColumn {
        column: String,
    },
    /// The table has a column nothing fills. Allowed: it will be null.
    Unfilled {
        column: String,
    },
}

impl MappingIssue {
    pub fn is_fatal(&self) -> bool {
        !matches!(self, Self::Unfilled { .. })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Mapping {
    pub kind: MappingKind,
    pub entries: Vec<Entry>,
}

/// `$` for the root, then `['name']`. Kusto reads the name as it stands, with
/// no escapes: `\'` in it finds nothing and leaves the column empty.
pub fn path_to(name: &str) -> String {
    let simple = !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if simple {
        format!("$.{name}")
    } else {
        format!("$['{name}']")
    }
}

/// Whether `path` has a `]` that does not end a `['name']` or `[0]` step.
fn has_unreachable_field(path: &str) -> bool {
    let mut rest = path;
    while let Some(at) = rest.find([']', '[']) {
        if rest[at..].starts_with(']') {
            return true;
        }
        let step = &rest[at + 1..];
        let Some(close) = step.find(']') else {
            return false;
        };
        let quote = step.chars().next().filter(|c| matches!(c, '\'' | '"'));
        if let Some(quote) = quote
            && (close < 2 || !step[..close].ends_with(quote))
        {
            return true;
        }
        rest = &step[close + 1..];
    }
    false
}

impl Mapping {
    /// Every column from the field of its own name or position.
    pub fn identity(kind: MappingKind, columns: &[ColumnSpec]) -> Self {
        let entries = columns
            .iter()
            .enumerate()
            .map(|(at, column)| Entry {
                column: column.name.clone(),
                ty: Some(column.ty),
                from: match kind {
                    MappingKind::Csv => at.to_string(),
                    _ => path_to(&column.name),
                },
                ..Entry::default()
            })
            .collect();
        Self { kind, entries }
    }

    /// `table` is the target's columns, when known.
    pub fn issues(&self, table: Option<&[ColumnSpec]>) -> Vec<MappingIssue> {
        let mut out = Vec::new();
        if self.entries.is_empty() {
            return vec![MappingIssue::Empty];
        }
        for (at, entry) in self.entries.iter().enumerate() {
            let column = entry.column.clone();
            if column.trim().is_empty() {
                out.push(MappingIssue::NoColumn { entry: at + 1 });
                continue;
            }
            if self.entries[..at].iter().any(|e| e.column == column) {
                out.push(MappingIssue::RepeatedColumn {
                    column: column.clone(),
                });
            }
            let known = table.map(|t| t.iter().find(|c| c.name == column));
            if known == Some(None) {
                out.push(MappingIssue::UnknownColumn {
                    column: column.clone(),
                });
            }
            let ty = known.flatten().map(|c| c.ty).or(entry.ty);
            let from = entry.from.trim();
            if let Some(transform) = entry.transform {
                if !self.kind.allows(transform) {
                    out.push(MappingIssue::TransformNotAllowed {
                        column: column.clone(),
                        transform,
                    });
                }
                if transform.makes_datetime() && ty.is_some_and(|ty| ty != ScalarType::DateTime) {
                    out.push(MappingIssue::TransformNeedsDatetime {
                        column: column.clone(),
                    });
                }
            }
            let standalone = entry.transform.is_some_and(Transform::needs_no_source);
            if entry.constant.is_some() || standalone {
                if !from.is_empty() {
                    out.push(MappingIssue::ConstantAndSource { column });
                }
            } else if from.is_empty() {
                out.push(MappingIssue::NoSource { column });
            } else if self.kind == MappingKind::Csv {
                if from.parse::<u32>().is_err() {
                    out.push(MappingIssue::BadPosition { column });
                }
            } else if !from.starts_with('$') {
                out.push(MappingIssue::BadPath { column });
            } else if self.kind == MappingKind::Json && has_unreachable_field(from) {
                out.push(MappingIssue::UnreachableField { column });
            }
        }
        for column in table.unwrap_or_default() {
            if !self.entries.iter().any(|e| e.column == column.name) {
                out.push(MappingIssue::Unfilled {
                    column: column.name.clone(),
                });
            }
        }
        out
    }

    pub fn to_json(&self) -> Value {
        Value::Array(
            self.entries
                .iter()
                .map(|entry| {
                    let mut properties = Map::new();
                    let from = entry.from.trim();
                    if !from.is_empty() {
                        let key = if self.kind == MappingKind::Csv {
                            "Ordinal"
                        } else {
                            "Path"
                        };
                        properties.insert(key.into(), json!(from));
                    }
                    if let Some(constant) = &entry.constant {
                        properties.insert("ConstValue".into(), json!(constant));
                    }
                    if let Some(transform) = entry.transform {
                        properties.insert("Transform".into(), json!(transform.name()));
                    }
                    let mut out = Map::new();
                    out.insert("Column".into(), json!(entry.column));
                    if let Some(ty) = entry.ty {
                        out.insert("Datatype".into(), json!(ty.kql()));
                    }
                    out.insert("Properties".into(), Value::Object(properties));
                    Value::Object(out)
                })
                .collect(),
        )
    }

    /// Read mapping JSON, in the current form or the older one with the
    /// properties beside `column`. `None` when anything in it would be lost.
    pub fn parse(kind: MappingKind, text: &str) -> Option<Self> {
        let json: Value = serde_json::from_str(text).ok()?;
        let entries = json
            .as_array()?
            .iter()
            .map(|item| {
                let item = item.as_object()?;
                let mut entry = Entry::default();
                let nested = item
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("properties"))
                    .and_then(|(_, value)| value.as_object());
                for (key, value) in item.iter().chain(nested.into_iter().flatten()) {
                    let text = match value {
                        Value::Null => continue,
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    match key.to_ascii_lowercase().as_str() {
                        "properties" => {}
                        "column" | "name" => entry.column = text,
                        "datatype" | "csldatatype" if text.is_empty() => {}
                        "datatype" | "csldatatype" => entry.ty = Some(ScalarType::parse(&text)?),
                        "ordinal" if kind == MappingKind::Csv => entry.from = text,
                        "path" if kind != MappingKind::Csv => entry.from = text,
                        "field" if matches!(kind, MappingKind::Avro | MappingKind::Parquet) => {
                            entry.from = path_to(&text);
                        }
                        "constvalue" | "constantvalue" => entry.constant = Some(text),
                        "transform" if text.is_empty() || text == "None" => {}
                        "transform" => entry.transform = Some(Transform::parse(&text)?),
                        _ => return None,
                    }
                }
                Some(entry)
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self { kind, entries })
    }

    /// Store the mapping on `table` under `name`, replacing one of that name.
    pub fn command(&self, table: &str, name: &str) -> String {
        format!(
            ".create-or-alter table {} ingestion {} mapping {} {}",
            entity(table),
            self.kind.keyword(),
            string_literal(name),
            string_literal(&self.to_json().to_string())
        )
    }
}

pub fn show_mappings(table: &str) -> String {
    format!(".show table {} ingestion mappings", entity(table))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn columns() -> Vec<ColumnSpec> {
        [
            ("id", ScalarType::Long),
            ("it's a.b", ScalarType::String),
            ("at", ScalarType::DateTime),
        ]
        .into_iter()
        .map(|(name, ty)| ColumnSpec {
            name: name.into(),
            ty,
        })
        .collect()
    }

    #[test]
    fn identity_mappings_have_no_issues_and_read_back() {
        for kind in MappingKind::ALL {
            let mapping = Mapping::identity(kind, &columns());
            assert_eq!(mapping.issues(Some(&columns())), []);
            assert_eq!(
                Mapping::parse(kind, &mapping.to_json().to_string()),
                Some(mapping)
            );
        }
    }

    /// Each form was loaded on a cluster: only the name as it stands was found.
    #[test]
    fn a_path_holds_the_name_without_escapes() {
        assert_eq!(path_to("id"), "$.id");
        assert_eq!(path_to("it's a.b"), "$['it's a.b']");
        assert_eq!(path_to(r"a\b"), r"$['a\b']");
        for (path, unreachable) in [
            ("$.a", false),
            ("$.a[0].b", false),
            ("$['it's a.b']", false),
            ("$['a[b']['c']", false),
            ("$['a]b']", true),
            ("$['a[0]']", true),
            ("$.a]b", true),
        ] {
            let mapping = Mapping {
                kind: MappingKind::Json,
                entries: vec![Entry {
                    column: "a".into(),
                    from: path.into(),
                    ..Entry::default()
                }],
            };
            assert_eq!(!mapping.issues(None).is_empty(), unreachable, "{path}");
        }
    }

    #[test]
    fn mistakes_are_found_before_a_load_fails_on_them() {
        let mut mapping = Mapping::identity(MappingKind::Csv, &columns());
        mapping.entries[0].from = "first".into();
        mapping.entries[1].column = "id".into();
        mapping.entries[2].transform = Some(Transform::DateTimeFromUnixSeconds);
        mapping.entries.push(Entry {
            column: "gone".into(),
            constant: Some("x".into()),
            from: "3".into(),
            ..Entry::default()
        });
        let of = |column: &str| column.to_string();
        assert_eq!(
            mapping.issues(Some(&columns())),
            [
                MappingIssue::BadPosition { column: of("id") },
                MappingIssue::RepeatedColumn { column: of("id") },
                MappingIssue::TransformNotAllowed {
                    column: of("at"),
                    transform: Transform::DateTimeFromUnixSeconds
                },
                MappingIssue::UnknownColumn { column: of("gone") },
                MappingIssue::ConstantAndSource { column: of("gone") },
                MappingIssue::Unfilled {
                    column: of("it's a.b")
                },
            ]
        );
        let mut json = Mapping::identity(MappingKind::Json, &columns());
        json.entries[0].transform = Some(Transform::DateTimeFromUnixSeconds);
        json.entries[1].from = "name".into();
        assert_eq!(
            json.issues(None),
            [
                MappingIssue::TransformNeedsDatetime { column: of("id") },
                MappingIssue::BadPath {
                    column: of("it's a.b")
                },
            ]
        );
        assert_eq!(Mapping::default().issues(None), [MappingIssue::Empty]);
    }

    #[test]
    fn reading_refuses_what_it_would_drop() {
        let old = r#"[{"column":"a","path":"$.a","datatype":"long","transform":null}]"#;
        let mapping = Mapping::parse(MappingKind::Json, old).unwrap();
        assert_eq!(mapping.entries[0].from, "$.a");
        for bad in [
            "{}",
            r#"[{"column":"a","Properties":{"Path":"$.a","NewThing":"x"}}]"#,
            r#"[{"column":"a","datatype":"vector"}]"#,
        ] {
            assert_eq!(Mapping::parse(MappingKind::Json, bad), None, "{bad}");
        }
    }

    #[test]
    fn a_command_quotes_names_and_paths() {
        let mapping = Mapping::identity(MappingKind::Json, &columns()[1..2]);
        let command = mapping.command("T'x", "m'1");
        assert!(
            command
                .starts_with(r".create-or-alter table ['T\'x'] ingestion json mapping 'm\'1' '[")
        );
        assert!(command.contains(r"$[\'it\'s a.b\']"), "{command}");
    }
}
