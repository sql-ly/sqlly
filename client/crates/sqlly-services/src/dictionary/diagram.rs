//! Entity diagrams as Mermaid text, in pieces small enough to read.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;

use sha2::{Digest, Sha256};

use super::catalog::{Catalog, ObjectId, Relation};
use super::page::{GENERATED, cardinality, code};

/// Tables in one diagram. Larger schemas become several diagrams.
const PER_DIAGRAM: usize = 40;

/// An identifier Mermaid accepts that depends on this name alone, so a new
/// table changes no other line.
fn entity(id: &ObjectId) -> String {
    let label = id.label();
    let mut out = String::from("t_");
    let mut changed = id.schema.contains('.') || id.name.contains('.');
    for ch in label.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else {
            changed |= !matches!(ch, '_' | '.');
            out.push('_');
        }
    }
    // `a_b.c` and `a.b_c` give the same letters.
    if changed || label.contains('_') {
        let hash = Sha256::digest(format!("{}\0{}", id.schema, id.name).as_bytes());
        for byte in hash.iter().take(3) {
            let _ = write!(out, "{byte:02x}");
        }
    }
    out
}

/// Attribute names and types take letters, digits, `_` and `-`.
fn word(text: &str, otherwise: &str) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    let out = out.trim_matches('_');
    if out.is_empty() {
        otherwise.to_string()
    } else if out.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{out}")
    } else {
        out.to_string()
    }
}

fn quoted(text: &str) -> String {
    let text = text
        .replace('#', "#35;")
        .replace('"', "#quot;")
        .replace(['\n', '\r'], " ");
    format!("\"{text}\"")
}

/// The key columns of `shown` and every relation between two of them.
pub fn mermaid(catalog: &Catalog, shown: &BTreeSet<ObjectId>) -> String {
    let mut out = String::from("```mermaid\nerDiagram\n");
    for id in shown {
        let Some(table) = catalog.table(id) else {
            continue;
        };
        let _ = write!(out, "    {}[{}]", entity(id), quoted(&id.label()));
        let mut attributes = String::new();
        for column in &table.columns {
            let foreign = catalog
                .outgoing(id)
                .iter()
                .any(|r| r.from_columns.contains(&column.name));
            let key = match (column.key.is_some(), foreign) {
                (true, true) => "PK, FK",
                (true, false) => "PK",
                (false, true) => "FK",
                (false, false) => continue,
            };
            let _ = writeln!(
                attributes,
                "        {} {} {key}",
                word(&column.type_name, "unknown"),
                word(&column.name, "column")
            );
        }
        if attributes.is_empty() {
            out.push('\n');
        } else {
            let _ = write!(out, " {{\n{attributes}    }}\n");
        }
    }
    for r in shown.iter().flat_map(|id| catalog.outgoing(id)) {
        if !shown.contains(&r.to) || catalog.table(&r.to).is_none() {
            continue;
        }
        let parent = if catalog.optional(r) { "|o" } else { "||" };
        let child = if catalog.one_to_one(r) { "o|" } else { "o{" };
        let _ = writeln!(
            out,
            "    {} {parent}--{child} {} : {}",
            entity(&r.to),
            entity(&r.from),
            quoted(&r.from_columns.join(", "))
        );
    }
    out.push_str("```\n");
    out
}

/// Connected tables stay together; a group past the limit is cut where the
/// walk from its first table reaches it.
fn pieces(tables: &BTreeSet<ObjectId>, relations: &[&Relation]) -> Vec<BTreeSet<ObjectId>> {
    let mut near: BTreeMap<&ObjectId, BTreeSet<&ObjectId>> = BTreeMap::new();
    for r in relations {
        near.entry(&r.from).or_default().insert(&r.to);
        near.entry(&r.to).or_default().insert(&r.from);
    }
    let mut left: BTreeSet<&ObjectId> = tables.iter().collect();
    let mut out: Vec<BTreeSet<ObjectId>> = Vec::new();
    while let Some(start) = left.pop_first() {
        let mut group = vec![start];
        let mut queue = VecDeque::from([start]);
        while let Some(at) = queue.pop_front() {
            for next in near.get(at).into_iter().flatten() {
                if left.remove(*next) {
                    group.push(*next);
                    queue.push_back(*next);
                }
            }
        }
        for part in group.chunks(PER_DIAGRAM) {
            let part: BTreeSet<ObjectId> = part.iter().map(|id| (*id).clone()).collect();
            match out.last_mut() {
                Some(last) if last.len() + part.len() <= PER_DIAGRAM => last.extend(part),
                _ => out.push(part),
            }
        }
    }
    out
}

/// The whole diagram page. Nothing is left out without a word: relations
/// that cross two diagrams and tables without any are listed as text.
pub fn render(catalog: &Catalog) -> String {
    let mut out = format!(
        "{GENERATED}\n# Relationships\n\nKey columns only. A line is one to one when the foreign key is also the whole primary key.\n"
    );
    let mut schemas: BTreeMap<&str, BTreeSet<ObjectId>> = BTreeMap::new();
    for table in &catalog.tables {
        schemas
            .entry(&table.id.schema)
            .or_default()
            .insert(table.id.clone());
    }
    let mut crossing: Vec<&Relation> = Vec::new();
    let mut alone: BTreeSet<&ObjectId> = catalog.tables.iter().map(|t| &t.id).collect();
    for r in &catalog.relations {
        alone.remove(&r.from);
        alone.remove(&r.to);
    }
    for (schema, tables) in &schemas {
        let inside: Vec<&Relation> = catalog
            .relations
            .iter()
            .filter(|r| r.from.schema == *schema && r.to.schema == *schema)
            .filter(|r| tables.contains(&r.from) && tables.contains(&r.to))
            .collect();
        let related: BTreeSet<ObjectId> = tables
            .iter()
            .filter(|id| !alone.contains(id))
            .cloned()
            .collect();
        let pieces = pieces(&related, &inside);
        for (at, piece) in pieces.iter().enumerate() {
            let name = if schema.is_empty() {
                "Tables".to_string()
            } else {
                code(schema)
            };
            if pieces.len() > 1 {
                let _ = writeln!(out, "\n## {name}, part {} of {}\n", at + 1, pieces.len());
            } else {
                let _ = writeln!(out, "\n## {name}\n");
            }
            out.push_str(&mermaid(catalog, piece));
        }
        crossing.extend(inside.iter().filter(|r| {
            !pieces
                .iter()
                .any(|p| p.contains(&r.from) && p.contains(&r.to))
        }));
    }
    crossing.extend(
        catalog
            .relations
            .iter()
            .filter(|r| r.from.schema != r.to.schema || catalog.table(&r.to).is_none()),
    );
    crossing.sort();
    crossing.dedup();
    if !crossing.is_empty() {
        out.push_str("\n## Between diagrams\n\n");
        for r in crossing {
            let _ = writeln!(
                out,
                "- {} ({}) refers to {} ({}), {}",
                code(&r.from.label()),
                r.from_columns.join(", "),
                code(&r.to.label()),
                r.to_columns.join(", "),
                cardinality(catalog, r)
            );
        }
    }
    if !alone.is_empty() {
        out.push_str("\n## Tables without a foreign key\n\n");
        for id in alone {
            let _ = writeln!(out, "- {}", code(&id.label()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::super::catalog::tests::{column, shop};
    use super::super::catalog::{Table, TableKind};
    use super::*;

    #[test]
    fn lines_show_keys_and_both_ends() {
        let text = render(&shop());
        assert!(text.contains("|o--o{"), "{text}");
        assert!(text.contains("[\"public.orders\"]"), "{text}");
        assert!(text.contains("bigint customer_id FK"), "{text}");
        assert!(!text.contains("numeric"), "{text}");
    }

    #[test]
    fn every_table_and_relation_of_a_large_schema_is_somewhere() {
        let mut catalog = shop();
        let id = |n: usize| ObjectId::new("s", format!("t{n:04}"));
        catalog.tables = (0..900)
            .map(|n| Table {
                id: id(n),
                kind: TableKind::Table,
                columns: vec![column("id", "int"), column("up", "int")],
                comment: String::new(),
            })
            .collect();
        catalog.relations = (1..900)
            .map(|n| Relation {
                from: id(n),
                from_columns: vec!["up".to_string()],
                to: id(n / 2),
                to_columns: vec!["id".to_string()],
            })
            .collect();
        let text = render(&catalog);
        for n in 0..900 {
            assert!(text.contains(&format!("[\"s.t{n:04}\"]")), "{n}");
        }
        let drawn = text.lines().filter(|l| l.contains("--o{")).count();
        let listed = text.lines().filter(|l| l.contains("refers to")).count();
        assert_eq!(drawn + listed, 899);
        for diagram in text.split("```mermaid").skip(1) {
            let body = diagram.split("```").next().unwrap_or_default();
            assert!(body.matches("[\"").count() <= PER_DIAGRAM);
        }
    }

    #[test]
    fn hostile_names_cannot_leave_their_quotes() {
        let mut catalog = shop();
        let from = catalog.tables[1].id.clone();
        let hostile = ObjectId::new("public", "x\"] }\n```");
        catalog.tables[1].id = hostile.clone();
        for r in &mut catalog.relations {
            if r.from == from {
                r.from = hostile.clone();
            }
        }
        let text = mermaid(
            &catalog,
            &catalog.tables.iter().map(|t| t.id.clone()).collect(),
        );
        assert_eq!(text.matches('"').count() % 2, 0, "{text}");
        assert!(!text.contains("x\"]"), "{text}");
        assert_eq!(text.lines().filter(|l| l.starts_with("```")).count(), 2);
    }

    #[test]
    fn similar_names_get_different_entities() {
        let a = entity(&ObjectId::new("a_b", "c"));
        let b = entity(&ObjectId::new("a", "b_c"));
        assert_ne!(a, b);
    }
}
