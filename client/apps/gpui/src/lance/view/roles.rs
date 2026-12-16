//! Semantic column roles (spec OBJ): which column is the stable ID, the text,
//! the vector and the media/source reference. SQLLY infers each role from the
//! schema and labels it as inferred; a user override is persisted per
//! connection profile and table and wins everywhere the role is a default.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sqlly_lance::{DataType, SchemaMetadata};

const STORE_VERSION: u32 = 1;
const STORE_FILE_NAME: &str = "lance-semantic-roles.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SemanticRole {
    Id,
    Text,
    Vector,
    Media,
}

impl SemanticRole {
    pub const ALL: [SemanticRole; 4] = [Self::Id, Self::Text, Self::Vector, Self::Media];
}

/// The user's choices for one table. `None` means "use the inferred column".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<String>,
}

impl RoleOverrides {
    pub fn get(&self, role: SemanticRole) -> Option<&str> {
        match role {
            SemanticRole::Id => self.id.as_deref(),
            SemanticRole::Text => self.text.as_deref(),
            SemanticRole::Vector => self.vector.as_deref(),
            SemanticRole::Media => self.media.as_deref(),
        }
    }

    pub fn set(&mut self, role: SemanticRole, column: Option<String>) {
        let slot = match role {
            SemanticRole::Id => &mut self.id,
            SemanticRole::Text => &mut self.text,
            SemanticRole::Vector => &mut self.vector,
            SemanticRole::Media => &mut self.media,
        };
        *slot = column;
    }

    pub fn is_empty(&self) -> bool {
        SemanticRole::ALL
            .iter()
            .all(|role| self.get(*role).is_none())
    }
}

/// Where a role's column came from, so the UI never presents a guess as fact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoleSource {
    User(String),
    Inferred(String),
    /// An override names a column the schema no longer has.
    MissingOverride(String),
    Unknown,
}

impl RoleSource {
    /// The column to use as a default, when there is one.
    pub fn column(&self) -> Option<&str> {
        match self {
            Self::User(column) | Self::Inferred(column) => Some(column),
            Self::MissingOverride(_) | Self::Unknown => None,
        }
    }
}

/// Every role resolved against a schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedRoles {
    pub id: RoleSource,
    pub text: RoleSource,
    pub vector: RoleSource,
    pub media: RoleSource,
}

impl ResolvedRoles {
    pub fn resolve(overrides: &RoleOverrides, schema: &SchemaMetadata) -> Self {
        let resolve = |role: SemanticRole| match overrides.get(role) {
            Some(column) if schema.arrow_schema.field_with_name(column).is_ok() => {
                RoleSource::User(column.to_string())
            }
            Some(column) => RoleSource::MissingOverride(column.to_string()),
            None => infer(role, schema).map_or(RoleSource::Unknown, RoleSource::Inferred),
        };
        Self {
            id: resolve(SemanticRole::Id),
            text: resolve(SemanticRole::Text),
            vector: resolve(SemanticRole::Vector),
            media: resolve(SemanticRole::Media),
        }
    }

    pub fn get(&self, role: SemanticRole) -> &RoleSource {
        match role {
            SemanticRole::Id => &self.id,
            SemanticRole::Text => &self.text,
            SemanticRole::Vector => &self.vector,
            SemanticRole::Media => &self.media,
        }
    }
}

/// Columns a role may point at, in schema order.
pub fn role_candidates(role: SemanticRole, schema: &SchemaMetadata) -> Vec<String> {
    schema
        .arrow_schema
        .fields()
        .iter()
        .filter(|field| fits(role, field.data_type()))
        .map(|field| field.name().clone())
        .collect()
}

fn fits(role: SemanticRole, data_type: &DataType) -> bool {
    match role {
        SemanticRole::Id => matches!(
            data_type,
            DataType::Int8
                | DataType::Int16
                | DataType::Int32
                | DataType::Int64
                | DataType::UInt8
                | DataType::UInt16
                | DataType::UInt32
                | DataType::UInt64
                | DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
        ),
        SemanticRole::Text => matches!(
            data_type,
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View
        ),
        SemanticRole::Vector => matches!(
            data_type,
            DataType::FixedSizeList(_, _) | DataType::List(_) | DataType::LargeList(_)
        ),
        SemanticRole::Media => matches!(
            data_type,
            DataType::Utf8
                | DataType::LargeUtf8
                | DataType::Utf8View
                | DataType::Binary
                | DataType::LargeBinary
                | DataType::BinaryView
        ),
    }
}

fn infer(role: SemanticRole, schema: &SchemaMetadata) -> Option<String> {
    match role {
        SemanticRole::Id => super::super::retrieval_backend::default_id_column(schema),
        // Only the schema's own vector evidence counts: a float list is not
        // assumed to be an embedding.
        SemanticRole::Vector => schema
            .vector_candidates
            .first()
            .map(|candidate| candidate.path.clone()),
        SemanticRole::Text => named(role, schema, &["text", "content", "chunk", "body"]),
        SemanticRole::Media => named(
            role,
            schema,
            &[
                "uri",
                "path",
                "image",
                "image_uri",
                "media",
                "source",
                "url",
            ],
        ),
    }
}

/// The first column of a fitting type whose name is one of `names` (in
/// `names` order); no type-only fallback, so a guess is never made from an
/// unrelated string column.
fn named(role: SemanticRole, schema: &SchemaMetadata, names: &[&str]) -> Option<String> {
    let candidates = role_candidates(role, schema);
    names.iter().find_map(|wanted| {
        candidates
            .iter()
            .find(|column| column.eq_ignore_ascii_case(wanted))
            .cloned()
    })
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    /// `<profile uuid>/<table>` → overrides.
    #[serde(default)]
    tables: BTreeMap<String, RoleOverrides>,
}

fn store_key(profile_id: uuid::Uuid, table: &str) -> String {
    format!("{profile_id}/{table}")
}

fn default_store_path() -> PathBuf {
    // Unit tests that drive the Overview tab must never touch the real store.
    if cfg!(test) {
        return std::env::temp_dir().join(format!(
            "sqlly-lance-roles-test-{}.json",
            std::process::id()
        ));
    }
    dirs::data_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("SQLLY")
        .join(STORE_FILE_NAME)
}

fn read_store(path: &Path) -> std::io::Result<StoreFile> {
    match std::fs::read_to_string(path) {
        Ok(text) => {
            let file: StoreFile = serde_json::from_str(&text)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            if file.version > STORE_VERSION {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "the semantic role file was written by a newer SQLLY",
                ));
            }
            Ok(file)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(StoreFile {
            version: STORE_VERSION,
            tables: BTreeMap::new(),
        }),
        Err(error) => Err(error),
    }
}

pub(crate) fn load_overrides_at(path: &Path, profile_id: uuid::Uuid, table: &str) -> RoleOverrides {
    read_store(path)
        .ok()
        .and_then(|mut file| file.tables.remove(&store_key(profile_id, table)))
        .unwrap_or_default()
}

pub(crate) fn save_overrides_at(
    path: &Path,
    profile_id: uuid::Uuid,
    table: &str,
    overrides: &RoleOverrides,
) -> std::io::Result<()> {
    let mut file = read_store(path)?;
    file.version = STORE_VERSION;
    let key = store_key(profile_id, table);
    if overrides.is_empty() {
        file.tables.remove(&key);
    } else {
        file.tables.insert(key, overrides.clone());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(&file)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    crate::fs_safe::write_atomic(path, body.as_bytes())
}

/// The persisted overrides for one table of one connection profile. Other
/// Lance panels read this to pick their default ID/text/vector/media column.
pub fn semantic_role_overrides(profile_id: uuid::Uuid, table: &str) -> RoleOverrides {
    load_overrides_at(&default_store_path(), profile_id, table)
}

/// The effective roles for a table: user overrides first, then labelled
/// inferences from `schema`.
pub fn semantic_roles(profile_id: uuid::Uuid, schema: &SchemaMetadata) -> ResolvedRoles {
    ResolvedRoles::resolve(&semantic_role_overrides(profile_id, &schema.table), schema)
}

pub(crate) fn save_semantic_role_overrides(
    profile_id: uuid::Uuid,
    table: &str,
    overrides: &RoleOverrides,
) -> std::io::Result<()> {
    save_overrides_at(&default_store_path(), profile_id, table, overrides)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use sqlly_lance::{Field, Schema, VectorColumn};

    use super::*;

    fn schema() -> SchemaMetadata {
        let vector =
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 3);
        SchemaMetadata {
            table: "products".into(),
            resolved_version: 2,
            arrow_schema: Arc::new(Schema::new(vec![
                Field::new("sku", DataType::Utf8, false),
                Field::new("title", DataType::Utf8, true),
                Field::new("image_uri", DataType::Utf8, true),
                Field::new("clip", vector.clone(), true),
                Field::new(
                    "samples",
                    DataType::List(Arc::new(Field::new("item", DataType::Float32, true))),
                    true,
                ),
            ])),
            vector_candidates: vec![VectorColumn {
                path: "clip".into(),
                dimensions: 3,
                element_type: DataType::Float32,
                nullable: true,
                metadata: HashMap::new(),
            }],
        }
    }

    #[test]
    fn inferred_roles_are_labelled_and_never_guess_text_from_any_string() {
        let roles = ResolvedRoles::resolve(&RoleOverrides::default(), &schema());
        assert_eq!(roles.id, RoleSource::Inferred("sku".into()));
        assert_eq!(roles.vector, RoleSource::Inferred("clip".into()));
        assert_eq!(roles.media, RoleSource::Inferred("image_uri".into()));
        assert_eq!(
            roles.text,
            RoleSource::Unknown,
            "`title` is not assumed to be the text"
        );
        assert_eq!(roles.text.column(), None);
    }

    #[test]
    fn user_overrides_win_and_stale_ones_are_reported_not_used() {
        let overrides = RoleOverrides {
            text: Some("title".into()),
            id: Some("gone".into()),
            ..Default::default()
        };
        let roles = ResolvedRoles::resolve(&overrides, &schema());
        assert_eq!(roles.text, RoleSource::User("title".into()));
        assert_eq!(roles.get(SemanticRole::Text).column(), Some("title"));
        assert_eq!(roles.id, RoleSource::MissingOverride("gone".into()));
        assert_eq!(roles.id.column(), None);
    }

    #[test]
    fn candidates_follow_the_role_type() {
        let schema = schema();
        assert_eq!(
            role_candidates(SemanticRole::Vector, &schema),
            ["clip", "samples"]
        );
        assert_eq!(
            role_candidates(SemanticRole::Text, &schema),
            ["sku", "title", "image_uri"]
        );
        assert!(role_candidates(SemanticRole::Id, &schema).contains(&"sku".to_string()));
    }

    #[test]
    fn overrides_persist_per_profile_and_table() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("roles.json");
        let first = uuid::Uuid::new_v4();
        let second = uuid::Uuid::new_v4();
        assert!(load_overrides_at(&path, first, "products").is_empty());

        let mut overrides = RoleOverrides::default();
        overrides.set(SemanticRole::Text, Some("title".into()));
        save_overrides_at(&path, first, "products", &overrides).unwrap();
        save_overrides_at(
            &path,
            second,
            "products",
            &RoleOverrides {
                id: Some("sku".into()),
                ..Default::default()
            },
        )
        .unwrap();

        assert_eq!(load_overrides_at(&path, first, "products"), overrides);
        assert!(load_overrides_at(&path, first, "other").is_empty());
        assert_eq!(
            load_overrides_at(&path, second, "products").id.as_deref(),
            Some("sku")
        );

        save_overrides_at(&path, first, "products", &RoleOverrides::default()).unwrap();
        assert!(load_overrides_at(&path, first, "products").is_empty());
        assert!(!load_overrides_at(&path, second, "products").is_empty());
    }

    #[test]
    fn a_newer_store_is_not_overwritten() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("roles.json");
        std::fs::write(&path, r#"{"version": 99, "tables": {}}"#).unwrap();
        let profile = uuid::Uuid::new_v4();
        assert!(load_overrides_at(&path, profile, "t").is_empty());
        assert!(save_overrides_at(&path, profile, "t", &RoleOverrides::default()).is_err());
        assert!(std::fs::read_to_string(&path).unwrap().contains("99"));
    }
}
