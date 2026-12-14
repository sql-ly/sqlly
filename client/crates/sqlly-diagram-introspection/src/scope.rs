//! Import scope: what part of a catalog an import reads.
//!
//! Spec §8 names the three scopes (`Database`, `Schemas`, `Entities`) and
//! their reference types verbatim. A scope never carries credentials: the
//! optional `connection_ref` names an entry in SQLLY's local connection
//! store, which is where secrets live.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sqlly_diagram_model::Dialect;

/// An error raised when an [`ImportScope`] or one of its references is
/// structurally unusable (empty, blank, or self-duplicating).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ScopeError {
    /// `Schemas` scope with no schemas listed.
    #[error("schemas scope lists no schemas")]
    EmptySchemas,
    /// `Entities` scope with no entities listed.
    #[error("entities scope lists no entities")]
    EmptyEntities,
    /// A schema or entity name that is empty or whitespace-only.
    #[error("blank {role} name in import scope")]
    BlankName {
        /// Which reference was blank (`schema`, `entity name`, …).
        role: &'static str,
    },
    /// The same schema listed twice (under the dialect's comparison policy
    /// when the caller deduplicates through [`fold_schema`]).
    #[error("duplicate schema in import scope: {0}")]
    DuplicateSchema(String),
    /// The same entity listed twice.
    #[error("duplicate entity in import scope: {0}")]
    DuplicateEntity(String),
}

/// Identifies the database catalog an import reads from.
///
/// `connection_ref` names a credential entry in SQLLY's local connection
/// store; the reference itself is not secret and the catalog never carries
/// credentials, passwords or tokens of any kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogRef {
    /// Engine dialect the catalog speaks.
    pub dialect: Dialect,
    /// Logical catalog or database name, as the engine spells it.
    pub catalog: String,
    /// Reference to a local SQLLY connection-store entry, when the import is
    /// tied to a live connection. `None` for provider-side portable imports.
    pub connection_ref: Option<String>,
}

impl CatalogRef {
    /// A catalog reference for a live connection.
    #[must_use]
    pub fn new(dialect: Dialect, catalog: impl Into<String>) -> Self {
        Self {
            dialect,
            catalog: catalog.into(),
            connection_ref: None,
        }
    }

    /// Attaches the local connection-store reference (never the credential).
    #[must_use]
    pub fn with_connection_ref(mut self, connection_ref: Option<String>) -> Self {
        self.connection_ref = connection_ref;
        self
    }
}

/// One schema selected for import.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SchemaRef {
    /// Schema name as the engine spells it.
    pub name: String,
}

impl SchemaRef {
    /// Wraps a schema name.
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self { name: name.into() }
    }
}

/// One hand-picked entity (table or view) selected for import.
///
/// `schema` is `None` for flat engines (SQLite/D1) or unqualified picks.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct QualifiedEntityRef {
    /// Owning schema, when the engine has schema namespaces.
    pub schema: Option<String>,
    /// Entity name as the engine spells it.
    pub name: String,
}

impl QualifiedEntityRef {
    /// Wraps a (schema-qualified) entity name.
    #[must_use]
    pub fn new(schema: Option<String>, name: impl Into<String>) -> Self {
        Self {
            schema,
            name: name.into(),
        }
    }

    /// The schema-qualified spelling (`schema.name`, or `name` when flat).
    #[must_use]
    pub fn qualified_name(&self) -> String {
        qualified_name(self.schema.as_deref(), &self.name)
    }
}

/// What part of a catalog an import reads, per Spec §8:
/// the whole database, selected schemas, or hand-picked tables.
///
/// The connection an import reads through is carried by the caller/provider
/// context, not by the `Entities` variant — credentials never ride in a
/// scope, and [`CatalogRef::connection_ref`] is only a store reference.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportScope {
    /// The entire catalog.
    Database {
        /// The catalog to read.
        catalog: CatalogRef,
    },
    /// Selected schemas of one catalog.
    Schemas {
        /// The catalog to read.
        catalog: CatalogRef,
        /// The schemas to read.
        schemas: Vec<SchemaRef>,
    },
    /// Hand-picked entities (table search / checklist workflow, Spec §8
    /// "User workflow" step 2).
    Entities {
        /// The picked entities.
        entities: Vec<QualifiedEntityRef>,
    },
}

impl ImportScope {
    /// The catalog reference for scopes that carry one (`Database`,
    /// `Schemas`). `None` for `Entities`, which pairs with a connection in
    /// the caller's context.
    #[must_use]
    pub const fn catalog(&self) -> Option<&CatalogRef> {
        match self {
            ImportScope::Database { catalog } | ImportScope::Schemas { catalog, .. } => {
                Some(catalog)
            }
            ImportScope::Entities { .. } => None,
        }
    }

    /// The dialect of the catalog behind this scope, when the scope carries
    /// one. `Entities` scopes get their dialect from the request context.
    #[must_use]
    pub const fn dialect(&self) -> Option<Dialect> {
        match self.catalog() {
            Some(catalog) => Some(catalog.dialect),
            None => None,
        }
    }

    /// Structural validation: names are non-blank, listed schemas/entities
    /// are unique by exact (case-preserving) spelling, and list scopes are
    /// non-empty. Exact comparison is deliberate — the *dialect* policy is
    /// applied by the provider once it knows the catalog, because
    /// `Entities` scopes carry no dialect of their own.
    pub fn validate(&self) -> Result<(), ScopeError> {
        match self {
            ImportScope::Database { .. } => Ok(()),
            ImportScope::Schemas { schemas, .. } => {
                if schemas.is_empty() {
                    return Err(ScopeError::EmptySchemas);
                }
                let mut seen = BTreeSet::new();
                for schema in schemas {
                    if schema.name.trim().is_empty() {
                        return Err(ScopeError::BlankName { role: "schema" });
                    }
                    if !seen.insert(schema.name.clone()) {
                        return Err(ScopeError::DuplicateSchema(schema.name.clone()));
                    }
                }
                Ok(())
            }
            ImportScope::Entities { entities } => {
                if entities.is_empty() {
                    return Err(ScopeError::EmptyEntities);
                }
                let mut seen = BTreeSet::new();
                for entity in entities {
                    if entity.name.trim().is_empty() {
                        return Err(ScopeError::BlankName {
                            role: "entity name",
                        });
                    }
                    if let Some(schema) = &entity.schema
                        && schema.trim().is_empty()
                    {
                        return Err(ScopeError::BlankName { role: "schema" });
                    }
                    if !seen.insert(entity.qualified_name()) {
                        return Err(ScopeError::DuplicateEntity(entity.qualified_name()));
                    }
                }
                Ok(())
            }
        }
    }
}

/// Joins an optional schema with an object name the way SQLLY spells
/// qualified names everywhere (`schema.name`; bare name when flat).
#[must_use]
pub fn qualified_name(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(schema) => format!("{schema}.{name}"),
        None => name.to_owned(),
    }
}

/// Folds a schema-qualified name under the dialect's identifier policy —
/// the key form for scope membership tests and refresh matching.
#[must_use]
pub fn fold_qualified_name(dialect: Dialect, schema: Option<&str>, name: &str) -> String {
    let fold = |name: &str| dialect.identifier_policy().fold(name);
    match schema {
        Some(schema) => format!("{}.{}", fold(schema), fold(name)),
        None => fold(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_ref_round_trips_without_credentials() {
        let json = r#"{
            "dialect": "postgres",
            "catalog": "shop",
            "connection_ref": "conn-7"
        }"#;
        let catalog: CatalogRef = serde_json::from_str(json).unwrap();
        assert_eq!(catalog.dialect, Dialect::Postgres);
        assert_eq!(catalog.catalog, "shop");
        assert_eq!(catalog.connection_ref.as_deref(), Some("conn-7"));
        let encoded = serde_json::to_string(&catalog).unwrap();
        assert!(!encoded.contains("password"));
        let decoded: CatalogRef = serde_json::from_str(&encoded).unwrap();
        assert_eq!(catalog, decoded);
    }

    #[test]
    fn scope_validation_rejects_empty_and_duplicate_lists() {
        let schemas = ImportScope::Schemas {
            catalog: CatalogRef::new(Dialect::Postgres, "shop"),
            schemas: vec![],
        };
        assert_eq!(schemas.validate(), Err(ScopeError::EmptySchemas));

        let duplicated = ImportScope::Schemas {
            catalog: CatalogRef::new(Dialect::Postgres, "shop"),
            schemas: vec![SchemaRef::new("public"), SchemaRef::new("public")],
        };
        assert_eq!(
            duplicated.validate(),
            Err(ScopeError::DuplicateSchema("public".into()))
        );

        let blank = ImportScope::Entities {
            entities: vec![QualifiedEntityRef::new(None, "  ")],
        };
        assert_eq!(
            blank.validate(),
            Err(ScopeError::BlankName {
                role: "entity name"
            })
        );

        let ok = ImportScope::Entities {
            entities: vec![
                QualifiedEntityRef::new(Some("dbo".into()), "customers"),
                QualifiedEntityRef::new(None, "sqlite_sequence"),
            ],
        };
        assert!(ok.validate().is_ok());
        assert!(ok.catalog().is_none());
        assert!(ok.dialect().is_none());
    }

    #[test]
    fn qualified_name_helpers() {
        assert_eq!(qualified_name(Some("dbo"), "customers"), "dbo.customers");
        assert_eq!(qualified_name(None, "customers"), "customers");
        assert_eq!(
            QualifiedEntityRef::new(Some("dbo".into()), "customers").qualified_name(),
            "dbo.customers"
        );
        assert_eq!(
            fold_qualified_name(Dialect::MySql, Some("App"), "Users"),
            "app.users"
        );
        assert_eq!(
            fold_qualified_name(Dialect::Postgres, Some("App"), "Users"),
            "App.Users"
        );
    }
}
