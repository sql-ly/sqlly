//! How tables relate: declared foreign keys, plus guesses from column names,
//! which are always marked as guesses. Also a Mermaid diagram.

use serde::{Deserialize, Serialize};

use super::catalog::{Catalog, Table};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Relation {
    /// The table that holds the reference, `schema.name`.
    pub child: String,
    pub child_columns: Vec<String>,
    pub parent: String,
    pub parent_columns: Vec<String>,
    /// Guessed from a column name, not declared.
    pub guessed: bool,
}

/// Declared foreign keys first, then guesses: a column named like the one
/// key column of exactly one other table, with the same type. A bare `Id` or
/// `Key` says nothing, so it is never matched.
pub fn relations(catalog: &Catalog) -> Vec<Relation> {
    let mut out: Vec<Relation> = Vec::new();
    for t in &catalog.tables {
        for f in t.foreign_keys.iter().filter(|f| f.is_known()) {
            out.push(Relation {
                child: t.full_name(),
                child_columns: f.columns.clone(),
                parent: format!("{}.{}", f.ref_schema, f.ref_table),
                parent_columns: f.ref_columns.clone(),
                guessed: false,
            });
        }
    }
    let single_key = |t: &Table| -> Option<String> {
        t.primary_key
            .iter()
            .chain(&t.uniques)
            .find(|k| k.columns.len() == 1)
            .map(|k| k.columns[0].clone())
    };
    let mut guesses = Vec::new();
    for t in &catalog.tables {
        for c in &t.columns {
            let declared = t
                .foreign_keys
                .iter()
                .any(|f| f.columns.iter().any(|n| n.eq_ignore_ascii_case(&c.name)));
            let bare = matches!(
                c.name.to_ascii_lowercase().as_str(),
                "id" | "key" | "code" | "name" | "date"
            );
            if declared || bare {
                continue;
            }
            let parents: Vec<&Table> = catalog
                .tables
                .iter()
                .filter(|p| p.full_name() != t.full_name())
                .filter(|p| {
                    single_key(p).is_some_and(|k| {
                        k.eq_ignore_ascii_case(&c.name)
                            && p.column(&k).is_some_and(|k| k.ty == c.ty)
                    })
                })
                .collect();
            if let [parent] = parents.as_slice() {
                guesses.push(Relation {
                    child: t.full_name(),
                    child_columns: vec![c.name.clone()],
                    parent: parent.full_name(),
                    parent_columns: single_key(parent).into_iter().collect(),
                    guessed: true,
                });
            }
        }
    }
    out.append(&mut guesses);
    out
}

/// A name Mermaid accepts in an `erDiagram`.
fn word(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    if !out.starts_with(|c: char| c.is_alphabetic()) {
        out.insert(0, 't');
    }
    out
}

/// A Mermaid `erDiagram`. Guessed relationships are drawn dashed.
pub fn mermaid(catalog: &Catalog) -> String {
    let mut out = String::from("erDiagram\n");
    let relations = relations(catalog);
    for t in &catalog.tables {
        out.push_str(&format!("    {} {{\n", word(&t.full_name())));
        for c in &t.columns {
            let in_key = |k: &[String]| k.iter().any(|n| n.eq_ignore_ascii_case(&c.name));
            let mut marks = Vec::new();
            if t.primary_key.as_ref().is_some_and(|k| in_key(&k.columns)) {
                marks.push("PK");
            }
            if t.foreign_keys.iter().any(|f| in_key(&f.columns)) {
                marks.push("FK");
            }
            let marks = if marks.is_empty() {
                String::new()
            } else {
                format!(" {}", marks.join(", "))
            };
            out.push_str(&format!(
                "        {} {}{marks}\n",
                word(&c.ty.name),
                word(&c.name)
            ));
        }
        out.push_str("    }\n");
    }
    for r in relations {
        out.push_str(&format!(
            "    {} ||{}o{{ {} : \"{}\"\n",
            word(&r.parent),
            if r.guessed { ".." } else { "--" },
            word(&r.child),
            r.child_columns.join(", ").replace('"', "'")
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::parse::parse_script;
    use super::*;

    #[test]
    fn guesses_are_marked_and_need_one_clear_parent() {
        let c = parse_script(
            "CREATE TABLE Customer (CustomerKey int PRIMARY KEY, Id int);
             CREATE TABLE Sale (Id int PRIMARY KEY, CustomerKey int, StoreKey int REFERENCES Store (StoreKey));
             CREATE TABLE Store (StoreKey int PRIMARY KEY, CustomerKey bigint);",
        )
        .catalog;
        let r = relations(&c);
        assert_eq!(r.len(), 2, "{r:?}");
        assert!(!r[0].guessed && r[0].parent == "dbo.Store");
        assert!(r[1].guessed && r[1].parent == "dbo.Customer" && r[1].child == "dbo.Sale");
        let m = mermaid(&c);
        assert!(m.contains("dbo_Customer ||..o{ dbo_Sale : \"CustomerKey\""));
        assert!(m.contains("dbo_Store ||--o{ dbo_Sale"));
    }

    #[test]
    fn odd_names_stay_valid() {
        assert_eq!(word("1 a-b"), "t1_a_b");
    }
}
