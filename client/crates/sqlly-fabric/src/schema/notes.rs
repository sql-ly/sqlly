//! Descriptions of tables and columns, kept by SQLLY because a warehouse has
//! no write path for extended properties. A description is found again by
//! workspace ID, item ID and object path, so renaming the workspace or the
//! warehouse keeps it. A renamed table or column does not keep its own: the
//! orphans are listed so they can be moved or deleted.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ResourceKey;

use super::catalog::{Catalog, CatalogPart};

/// Longest description kept, in characters.
pub const MAX_NOTE: usize = 4_000;

/// `schema.table` or `schema.table` plus a column.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NotePath {
    pub schema: String,
    pub object: String,
    pub column: Option<String>,
}

impl NotePath {
    pub fn label(&self) -> String {
        match &self.column {
            Some(c) => format!("{}.{}.{c}", self.schema, self.object),
            None => format!("{}.{}", self.schema, self.object),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    path: NotePath,
    text: String,
}

/// One account's descriptions: a list per item, so JSON keys stay plain.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notes {
    items: BTreeMap<String, Vec<Entry>>,
}

fn item_id(item: &ResourceKey) -> String {
    format!("{}/{}", item.workspace_id, item.item_id)
}

impl Notes {
    pub fn get(&self, item: &ResourceKey, path: &NotePath) -> Option<&str> {
        self.items
            .get(&item_id(item))?
            .iter()
            .find(|e| e.path == *path)
            .map(|e| e.text.as_str())
    }

    /// Sets a description; blank text removes it. Text past [`MAX_NOTE`]
    /// characters is refused, not cut.
    pub fn set(&mut self, item: &ResourceKey, path: NotePath, text: &str) -> Result<(), usize> {
        let text = text.trim();
        let length = text.chars().count();
        if length > MAX_NOTE {
            return Err(length);
        }
        let entries = self.items.entry(item_id(item)).or_default();
        entries.retain(|e| e.path != path);
        if !text.is_empty() {
            entries.push(Entry {
                path,
                text: text.to_string(),
            });
            entries.sort_by(|a, b| a.path.cmp(&b.path));
        }
        if entries.is_empty() {
            self.items.remove(&item_id(item));
        }
        Ok(())
    }

    pub fn count(&self, item: &ResourceKey) -> usize {
        self.items.get(&item_id(item)).map_or(0, Vec::len)
    }

    /// Descriptions of objects that are no longer in the catalog. Empty when
    /// the catalog was not read whole.
    pub fn orphans(&self, item: &ResourceKey, catalog: &Catalog) -> Vec<NotePath> {
        if catalog.is_unread(CatalogPart::Columns) || catalog.is_unread(CatalogPart::Modules) {
            return Vec::new();
        }
        self.items
            .get(&item_id(item))
            .into_iter()
            .flatten()
            .filter(|e| match &e.path.column {
                Some(c) => catalog
                    .table(&e.path.schema, &e.path.object)
                    .is_none_or(|t| t.column(c).is_none()),
                None => !catalog.has_object(&e.path.schema, &e.path.object),
            })
            .map(|e| e.path.clone())
            .collect()
    }

    /// Every table and column with its description, as Markdown.
    pub fn dictionary(&self, item: &ResourceKey, title: &str, catalog: &Catalog) -> String {
        let cell = |text: &str| text.replace('|', "\\|").replace(['\r', '\n'], " ");
        let mut out = format!("# {}\n", cell(title));
        for t in &catalog.tables {
            let path = |column: Option<&str>| NotePath {
                schema: t.schema.clone(),
                object: t.name.clone(),
                column: column.map(str::to_string),
            };
            out.push_str(&format!("\n## {}\n\n", cell(&t.full_name())));
            if let Some(text) = self.get(item, &path(None)) {
                out.push_str(&format!("{text}\n\n"));
            }
            out.push_str("| Column | Type | Description |\n|---|---|---|\n");
            for c in &t.columns {
                out.push_str(&format!(
                    "| {} | {} | {} |\n",
                    cell(&c.name),
                    c.ty.render(),
                    cell(self.get(item, &path(Some(&c.name))).unwrap_or_default())
                ));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_script;
    use super::*;

    fn item(id: &str) -> ResourceKey {
        ResourceKey {
            workspace_id: "w".into(),
            item_id: id.into(),
        }
    }

    fn path(object: &str, column: Option<&str>) -> NotePath {
        NotePath {
            schema: "dbo".into(),
            object: object.into(),
            column: column.map(str::to_string),
        }
    }

    #[test]
    fn descriptions_belong_to_one_item() {
        let mut n = Notes::default();
        n.set(&item("a"), path("t", None), " Sales ").unwrap();
        assert_eq!(n.get(&item("a"), &path("t", None)), Some("Sales"));
        assert_eq!(n.get(&item("b"), &path("t", None)), None);
        let text = serde_json::to_string(&n).unwrap();
        assert_eq!(serde_json::from_str::<Notes>(&text).unwrap(), n);
        n.set(&item("a"), path("t", None), "  ").unwrap();
        assert_eq!(n, Notes::default());
    }

    #[test]
    fn a_long_description_is_refused_and_the_old_one_stays() {
        let mut n = Notes::default();
        n.set(&item("a"), path("t", None), "old").unwrap();
        assert!(
            n.set(&item("a"), path("t", None), &"x".repeat(MAX_NOTE + 1))
                .is_err()
        );
        assert_eq!(n.get(&item("a"), &path("t", None)), Some("old"));
    }

    #[test]
    fn orphans_need_a_whole_read() {
        let mut n = Notes::default();
        n.set(&item("a"), path("t", Some("gone")), "x").unwrap();
        n.set(&item("a"), path("t", Some("x")), "y").unwrap();
        let mut c = parse_script("CREATE TABLE t (x int)").catalog;
        assert_eq!(n.orphans(&item("a"), &c), [path("t", Some("gone"))]);
        assert!(
            n.dictionary(&item("a"), "W", &c)
                .contains("| x | int | y |")
        );
        c.apply(CatalogPart::Columns, Err("denied".into()));
        assert!(n.orphans(&item("a"), &c).is_empty());
    }
}
