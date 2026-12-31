//! Gathers what one graph is built from: a Git folder, or items and
//! definitions someone already downloaded.

use super::build::{CatalogModule, Input, KnownTable, build, can_hold_lineage};
use super::graph::{ColumnGraph, Limits};
use crate::definition::{DecodedDefinition, DecodedPart, decode_definition};
use crate::git_diff::LocalGitFolder;
use crate::model::{
    Inventory, Item, ItemType, Operation, ResourceKey, Support, documented_support,
};
use crate::rest::{FabricClient, FabricTransport, Sleeper};

/// Owned input for [`build`].
#[derive(Clone, Debug, Default)]
pub struct Material {
    pub items: Vec<Item>,
    pub workspaces: Vec<(String, String)>,
    pub definitions: Vec<(ResourceKey, DecodedDefinition)>,
    pub tables: Vec<KnownTable>,
    pub modules: Vec<CatalogModule>,
    pub aliases: Vec<(String, ResourceKey)>,
    pub events: Vec<(String, String)>,
    pub refused: Vec<(ResourceKey, String)>,
    pub sql_read: Vec<ResourceKey>,
    pub unlisted: Vec<(String, String)>,
    /// `(path, text)` of files that belong to no item.
    pub loose: Vec<(String, String)>,
}

/// The views, procedures, functions and triggers of a SQL store. A hidden or
/// encrypted module comes back with a NULL text and stays in the list.
pub const MODULES_SQL: &str = "SELECT s.name AS schema_name, o.name AS module_name, m.definition\nFROM sys.objects AS o\nJOIN sys.schemas AS s ON s.schema_id = o.schema_id\nLEFT JOIN sys.sql_modules AS m ON m.object_id = o.object_id\nWHERE o.type IN ('V', 'P', 'FN', 'IF', 'TF', 'TR') AND o.is_ms_shipped = 0\nORDER BY s.name, o.name;";

/// Every base table's columns, in order.
pub const TABLES_SQL: &str = "SELECT c.TABLE_SCHEMA, c.TABLE_NAME, c.COLUMN_NAME\nFROM INFORMATION_SCHEMA.COLUMNS AS c\nJOIN INFORMATION_SCHEMA.TABLES AS t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME\nWHERE t.TABLE_TYPE = 'BASE TABLE'\nORDER BY c.TABLE_SCHEMA, c.TABLE_NAME, c.ORDINAL_POSITION;";

/// Other names tables have. Fabric warehouses take no synonyms today, SQL
/// databases do.
pub const SYNONYMS_SQL: &str = "SELECT s.name AS schema_name, y.name AS synonym_name, y.base_object_name\nFROM sys.synonyms AS y\nJOIN sys.schemas AS s ON s.schema_id = y.schema_id\nORDER BY s.name, y.name;";

/// Rows a query may return before its result counts as cut short.
pub const CATALOG_ROWS: usize = 200_000;

/// One row of three text cells; `None` is NULL.
pub type CatalogRow = [Option<String>; 3];

/// What a store's catalog said.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StoreSql {
    pub modules: Vec<CatalogModule>,
    pub tables: Vec<KnownTable>,
}

/// Turns the rows of [`MODULES_SQL`], [`TABLES_SQL`] and [`SYNONYMS_SQL`]
/// into one store's SQL. A store that would not give its synonyms (`None`)
/// has that listed as something nobody could read. `None` comes back when the module list filled [`CATALOG_ROWS`]: part of the
/// store's SQL is then missing, and it must not count as read.
pub fn store_sql(
    item: &ResourceKey,
    modules: Vec<CatalogRow>,
    columns: Vec<CatalogRow>,
    synonyms: Option<Vec<CatalogRow>>,
) -> Option<StoreSql> {
    if modules.len() >= CATALOG_ROWS {
        return None;
    }
    let cut = columns.len() >= CATALOG_ROWS;
    let mut out = StoreSql::default();
    for [schema, name, sql] in modules {
        let (Some(schema), Some(name)) = (schema, name) else {
            continue;
        };
        out.modules.push(CatalogModule {
            item: item.clone(),
            schema,
            name,
            sql: sql.filter(|s| !s.trim().is_empty()),
        });
    }
    let quoted = |s: &str| format!("[{}]", s.replace(']', "]]"));
    match synonyms.filter(|rows| rows.len() < CATALOG_ROWS) {
        None => out.modules.push(CatalogModule {
            item: item.clone(),
            schema: "sys".into(),
            name: "synonyms".into(),
            sql: None,
        }),
        Some(rows) => {
            for [schema, name, base] in rows {
                let (Some(schema), Some(name)) = (schema, name) else {
                    continue;
                };
                // The base name comes back as it was written, brackets and all.
                let sql = base.filter(|b| !b.trim().is_empty()).map(|base| {
                    format!(
                        "CREATE SYNONYM {}.{} FOR {base};",
                        quoted(&schema),
                        quoted(&name)
                    )
                });
                out.modules.push(CatalogModule {
                    item: item.clone(),
                    schema,
                    name,
                    sql,
                });
            }
        }
    }
    for [schema, name, column] in columns {
        let (Some(schema), Some(name), Some(column)) = (schema, name, column) else {
            continue;
        };
        match out.tables.last_mut() {
            Some(t) if t.schema == schema && t.name == name => t.columns.push(column),
            _ => out.tables.push(KnownTable {
                item: item.clone(),
                schema,
                name,
                columns: vec![column],
            }),
        }
    }
    // A column list must be complete to count as known.
    if cut {
        out.tables.pop();
    }
    Some(out)
}

/// What an inventory could not list: workspaces that failed, and an item
/// list Fabric cut short.
pub fn unlisted(inventory: &Inventory) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = inventory
        .failed_workspaces
        .iter()
        .map(|w| (w.name.clone(), w.reason.clone()))
        .collect();
    if !inventory.complete && out.is_empty() {
        out.push((
            "Item list".into(),
            "Fabric did not return every page of the list.".into(),
        ));
    }
    out
}

const MAX_PART_BYTES: usize = 8 * 1024 * 1024;

/// The workspace of every item read from a Git folder.
const GIT_WORKSPACE: &str = "git";

impl Material {
    /// The items of a Git folder, as
    /// [`crate::git_diff::read_local_git_folder`] returned them. A folder is
    /// one workspace: Fabric connects one workspace to one folder.
    pub fn from_git(folder: LocalGitFolder, name: &str) -> Self {
        let mut out = Self {
            workspaces: vec![(GIT_WORKSPACE.into(), name.into())],
            unlisted: folder
                .skipped
                .into_iter()
                .chain(folder.unread)
                .map(|s| (s.path, s.reason))
                .collect(),
            loose: folder.loose.into_iter().map(|f| (f.path, f.text)).collect(),
            ..Self::default()
        };
        for item in folder.items {
            // The folder is unique; a logical ID copied with its folder is not.
            let key = ResourceKey {
                workspace_id: GIT_WORKSPACE.into(),
                item_id: item.relative_dir.clone(),
            };
            if let Some(id) = item
                .logical_id
                .filter(|id| id != crate::evidence::EMPTY_GUID)
            {
                out.aliases.push((id, key.clone()));
            }
            out.items.push(Item {
                key: key.clone(),
                item_type: item.item_type,
                display_name: item.display_name,
                description: None,
                folder_id: None,
            });
            let parts = item
                .parts
                .into_iter()
                .map(|p| DecodedPart {
                    path: p.path,
                    kind: p.kind,
                    bytes: p.bytes,
                    sha256: p.sha256,
                    text: p.text,
                })
                .collect();
            out.definitions.push((
                key,
                DecodedDefinition {
                    parts,
                    ..DecodedDefinition::default()
                },
            ));
        }
        out
    }

    /// Downloads the definitions of up to `max_items` items of `inventory`,
    /// the ones that hold code or mappings and lakehouses for their
    /// shortcuts. What cannot be read is recorded with the reason, never
    /// dropped. `on_each` gets `(done, total)`.
    pub async fn from_service<T, S>(
        client: &FabricClient<'_, T, S>,
        inventory: &Inventory,
        max_items: usize,
        mut on_each: impl FnMut(usize, usize),
    ) -> Self
    where
        T: FabricTransport + ?Sized,
        S: Sleeper + ?Sized,
    {
        let mut out = Self {
            items: inventory.items.clone(),
            workspaces: inventory
                .workspaces
                .iter()
                .map(|w| (w.id.clone(), w.display_name.clone()))
                .collect(),
            unlisted: unlisted(inventory),
            ..Self::default()
        };
        let mut keys: Vec<ResourceKey> = Vec::new();
        for item in &inventory.items {
            let holds = can_hold_lineage(&item.item_type);
            if !holds && item.item_type != ItemType::Lakehouse {
                continue;
            }
            if documented_support(&item.item_type, Operation::ReadDefinition)
                == Support::NotSupported
            {
                out.refused.push((
                    item.key.clone(),
                    "Fabric has no definition for this item; its SQL is read over a SQL connection."
                        .into(),
                ));
            } else if keys.len() < max_items {
                keys.push(item.key.clone());
            } else {
                out.refused.push((
                    item.key.clone(),
                    format!("Not requested: over the limit of {max_items} items."),
                ));
            }
        }
        let total = keys.len();
        let mut done = 0;
        let fetched = client
            .get_definitions(&keys, 4, |_, _| {
                done += 1;
                on_each(done, total);
            })
            .await;
        let mut missing: std::collections::BTreeSet<ResourceKey> = keys.into_iter().collect();
        for (key, result) in fetched {
            missing.remove(&key);
            match result {
                Ok(raw) => out
                    .definitions
                    .push((key, decode_definition(&raw, MAX_PART_BYTES))),
                Err(e) => out.refused.push((key, e.to_string())),
            }
        }
        out.refused.extend(missing.into_iter().map(|key| {
            (
                key,
                "Not requested: Fabric was throttling requests.".to_string(),
            )
        }));
        // Reading order must not depend on which reply came first.
        out.definitions.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Adds a script of `CREATE` statements as the SQL of the item called
    /// `name`, for items Fabric gives no definition for.
    pub fn add_sql(&mut self, name: &str, sql: String) -> Result<(), String> {
        let item = self.item_named(name)?;
        self.modules.push(CatalogModule {
            item,
            schema: "dbo".into(),
            name: name.into(),
            sql: Some(sql),
        });
        Ok(())
    }

    /// Says that `id`, an ID the definitions use, is the item called `name`
    /// (`GoldLakehouse`, or `GoldLakehouse.Lakehouse` when several items
    /// share the name).
    pub fn map_id(&mut self, id: &str, name: &str) -> Result<(), String> {
        let key = self.item_named(name)?;
        self.aliases.push((id.to_string(), key));
        Ok(())
    }

    fn item_named(&self, name: &str) -> Result<ResourceKey, String> {
        let found: Vec<&Item> = self
            .items
            .iter()
            .filter(|i| {
                i.display_name.eq_ignore_ascii_case(name)
                    || format!("{}.{}", i.display_name, i.item_type.api_name())
                        .eq_ignore_ascii_case(name)
            })
            .collect();
        match found.as_slice() {
            [one] => Ok(one.key.clone()),
            [] => Err(format!("no item is called `{name}`")),
            many => Err(format!(
                "`{name}` fits {} items; add the type, as in {}",
                many.len(),
                many.iter()
                    .map(|i| format!("`{}.{}`", i.display_name, i.item_type.api_name()))
                    .collect::<Vec<_>>()
                    .join(" or ")
            )),
        }
    }

    pub fn build(
        &self,
        limits: Limits,
        cancelled: &(dyn Fn() -> bool + Sync),
        progress: &mut (dyn FnMut(usize, usize) + Send),
    ) -> Option<ColumnGraph> {
        let definitions: Vec<(ResourceKey, &DecodedDefinition)> = self
            .definitions
            .iter()
            .map(|(k, d)| (k.clone(), d))
            .collect();
        build(
            &Input {
                items: &self.items,
                workspaces: &self.workspaces,
                definitions: &definitions,
                tables: &self.tables,
                modules: &self.modules,
                aliases: &self.aliases,
                events: &self.events,
                refused: &self.refused,
                sql_read: &self.sql_read,
                unlisted: &self.unlisted,
                loose: &self.loose,
            },
            limits,
            cancelled,
            progress,
        )
    }
}
