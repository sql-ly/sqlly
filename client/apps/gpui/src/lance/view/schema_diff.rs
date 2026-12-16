//! Field-level comparison of two Arrow schemas (spec OBJ: "compare schemas
//! between versions and connections"): which fields were added or removed,
//! and which changed type, nullability or field metadata, plus whether the
//! two `schema_fingerprint`s match. Pure logic, no GPUI.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use sqlly_lance::{DataType, FieldRef, Schema, schema_fingerprint};

/// Where a compared schema came from, for the result header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemaSide {
    pub connection: String,
    pub table: String,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FieldChangeKind {
    Added,
    Removed,
    Changed,
}

/// One field that differs. `left_*`/`right_*` are `None` where the field
/// does not exist on that side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FieldChange {
    pub path: String,
    pub kind: FieldChangeKind,
    pub left_type: Option<String>,
    pub right_type: Option<String>,
    pub left_nullable: Option<bool>,
    pub right_nullable: Option<bool>,
    pub type_changed: bool,
    pub nullability_changed: bool,
    /// Metadata keys added, removed or given a new value.
    pub metadata_keys: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SchemaDiff {
    pub left: SchemaSide,
    pub right: SchemaSide,
    pub left_fingerprint: String,
    pub right_fingerprint: String,
    pub changes: Vec<FieldChange>,
}

impl SchemaDiff {
    pub fn fingerprints_equal(&self) -> bool {
        self.left_fingerprint == self.right_fingerprint
    }

    pub fn is_identical(&self) -> bool {
        self.changes.is_empty()
    }
}

#[derive(Debug, Clone)]
struct FlatField {
    shallow_type: String,
    nullable: bool,
    metadata: BTreeMap<String, String>,
}

/// Compares `left` with `right`. Fields are matched by their dotted path
/// (`parent.child`, list items as `parent.item`), so a nested change is
/// reported on the nested field and its container only when the container's
/// own shape (for example a fixed-size list's length) changed. Rows follow
/// the left schema's order, then fields only the right schema has.
pub(crate) fn diff_schemas(
    left_side: SchemaSide,
    left: &Schema,
    right_side: SchemaSide,
    right: &Schema,
) -> SchemaDiff {
    let left_fields = flatten(left);
    let right_fields = flatten(right);
    let right_lookup: HashMap<&str, &FlatField> = right_fields
        .iter()
        .map(|(path, field)| (path.as_str(), field))
        .collect();
    let left_paths: BTreeSet<&str> = left_fields.iter().map(|(path, _)| path.as_str()).collect();
    let mut changes = Vec::new();
    for (path, field) in &left_fields {
        match right_lookup.get(path.as_str()) {
            None => changes.push(FieldChange {
                path: path.clone(),
                kind: FieldChangeKind::Removed,
                left_type: Some(field.shallow_type.clone()),
                right_type: None,
                left_nullable: Some(field.nullable),
                right_nullable: None,
                type_changed: false,
                nullability_changed: false,
                metadata_keys: Vec::new(),
            }),
            Some(other) => {
                let type_changed = field.shallow_type != other.shallow_type;
                let nullability_changed = field.nullable != other.nullable;
                let metadata_keys = metadata_changes(&field.metadata, &other.metadata);
                if type_changed || nullability_changed || !metadata_keys.is_empty() {
                    changes.push(FieldChange {
                        path: path.clone(),
                        kind: FieldChangeKind::Changed,
                        left_type: Some(field.shallow_type.clone()),
                        right_type: Some(other.shallow_type.clone()),
                        left_nullable: Some(field.nullable),
                        right_nullable: Some(other.nullable),
                        type_changed,
                        nullability_changed,
                        metadata_keys,
                    });
                }
            }
        }
    }
    for (path, field) in &right_fields {
        if !left_paths.contains(path.as_str()) {
            changes.push(FieldChange {
                path: path.clone(),
                kind: FieldChangeKind::Added,
                left_type: None,
                right_type: Some(field.shallow_type.clone()),
                left_nullable: None,
                right_nullable: Some(field.nullable),
                type_changed: false,
                nullability_changed: false,
                metadata_keys: Vec::new(),
            });
        }
    }
    SchemaDiff {
        left: left_side,
        right: right_side,
        left_fingerprint: schema_fingerprint(left),
        right_fingerprint: schema_fingerprint(right),
        changes,
    }
}

fn flatten(schema: &Schema) -> Vec<(String, FlatField)> {
    let mut output = Vec::new();
    for field in schema.fields() {
        flatten_field(field, "", &mut output);
    }
    output
}

fn flatten_field(field: &FieldRef, parent: &str, output: &mut Vec<(String, FlatField)>) {
    let path = if parent.is_empty() {
        field.name().clone()
    } else {
        format!("{parent}.{}", field.name())
    };
    output.push((
        path.clone(),
        FlatField {
            shallow_type: shallow_type(field.data_type()),
            nullable: field.is_nullable(),
            metadata: field
                .metadata()
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        },
    ));
    match field.data_type() {
        DataType::Struct(children) => {
            for child in children {
                flatten_field(child, &path, output);
            }
        }
        DataType::List(child)
        | DataType::LargeList(child)
        | DataType::FixedSizeList(child, _)
        | DataType::Map(child, _) => flatten_field(child, &path, output),
        _ => {}
    }
}

/// The type without its children, which are compared as their own paths.
fn shallow_type(data_type: &DataType) -> String {
    match data_type {
        DataType::Struct(_) => "Struct".to_string(),
        DataType::List(_) => "List".to_string(),
        DataType::LargeList(_) => "LargeList".to_string(),
        DataType::FixedSizeList(_, size) => format!("FixedSizeList({size})"),
        DataType::Map(_, sorted) => format!("Map(sorted: {sorted})"),
        other => other.to_string(),
    }
}

fn metadata_changes(
    left: &BTreeMap<String, String>,
    right: &BTreeMap<String, String>,
) -> Vec<String> {
    let keys: BTreeSet<&String> = left.keys().chain(right.keys()).collect();
    keys.into_iter()
        .filter(|key| left.get(*key) != right.get(*key))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sqlly_lance::Field;

    use super::*;

    fn side(version: u64) -> SchemaSide {
        SchemaSide {
            connection: "local".into(),
            table: "chunks".into(),
            version,
        }
    }

    fn vector(dimensions: i32) -> DataType {
        DataType::FixedSizeList(
            Arc::new(Field::new("item", DataType::Float32, true)),
            dimensions,
        )
    }

    fn base() -> Schema {
        Schema::new(vec![
            Field::new("id", DataType::Int64, false),
            Field::new("text", DataType::Utf8, true).with_metadata(
                [("lance-encoding:compression".to_string(), "zstd".to_string())].into(),
            ),
            Field::new("embedding", vector(768), true),
            Field::new(
                "meta",
                DataType::Struct(
                    vec![
                        Field::new("source", DataType::Utf8, true),
                        Field::new("page", DataType::Int32, true),
                    ]
                    .into(),
                ),
                true,
            ),
        ])
    }

    #[test]
    fn identical_schemas_have_no_changes_and_equal_fingerprints() {
        let diff = diff_schemas(side(1), &base(), side(2), &base());
        assert!(diff.is_identical());
        assert!(diff.fingerprints_equal());
        assert!(diff.left_fingerprint.starts_with("sha256:schema-v1:"));
        assert_eq!(diff.right.version, 2);
    }

    #[test]
    fn added_removed_and_changed_fields_are_reported_by_path() {
        let right = Schema::new(vec![
            // Nullability changed.
            Field::new("id", DataType::Int64, true),
            // Metadata changed only.
            Field::new("text", DataType::Utf8, true),
            // Dimension changed.
            Field::new("embedding", vector(1024), true),
            Field::new(
                "meta",
                DataType::Struct(
                    vec![
                        Field::new("source", DataType::LargeUtf8, true),
                        Field::new("lang", DataType::Utf8, true),
                    ]
                    .into(),
                ),
                true,
            ),
            Field::new("created_at", DataType::Utf8, true),
        ]);
        let diff = diff_schemas(side(1), &base(), side(5), &right);
        assert!(!diff.fingerprints_equal());
        let summary: Vec<(&str, &FieldChangeKind)> = diff
            .changes
            .iter()
            .map(|change| (change.path.as_str(), &change.kind))
            .collect();
        assert_eq!(
            summary,
            [
                ("id", &FieldChangeKind::Changed),
                ("text", &FieldChangeKind::Changed),
                ("embedding", &FieldChangeKind::Changed),
                ("meta.source", &FieldChangeKind::Changed),
                ("meta.page", &FieldChangeKind::Removed),
                ("meta.lang", &FieldChangeKind::Added),
                ("created_at", &FieldChangeKind::Added),
            ]
        );
        let id = &diff.changes[0];
        assert!(id.nullability_changed && !id.type_changed);
        assert_eq!(
            (id.left_nullable, id.right_nullable),
            (Some(false), Some(true))
        );
        let text = &diff.changes[1];
        assert!(!text.type_changed && !text.nullability_changed);
        assert_eq!(text.metadata_keys, ["lance-encoding:compression"]);
        let embedding = &diff.changes[2];
        assert!(embedding.type_changed);
        assert_eq!(embedding.left_type.as_deref(), Some("FixedSizeList(768)"));
        assert_eq!(embedding.right_type.as_deref(), Some("FixedSizeList(1024)"));
        // The struct itself kept its shape; only its children differ.
        assert!(!diff.changes.iter().any(|change| change.path == "meta"));
        let removed = &diff.changes[4];
        assert_eq!(removed.right_type, None);
        assert_eq!(removed.left_type.as_deref(), Some("Int32"));
    }

    #[test]
    fn metadata_only_differences_keep_the_fingerprint_equal() {
        // The fingerprint ignores field metadata; the diff still shows it.
        let mut fields: Vec<Field> = base()
            .fields()
            .iter()
            .map(|field| field.as_ref().clone())
            .collect();
        fields[1] = Field::new("text", DataType::Utf8, true);
        let right = Schema::new(fields);
        let diff = diff_schemas(side(1), &base(), side(1), &right);
        assert!(diff.fingerprints_equal());
        assert_eq!(diff.changes.len(), 1);
        assert_eq!(diff.changes[0].metadata_keys.len(), 1);
    }
}
