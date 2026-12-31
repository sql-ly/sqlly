//! A small Fabric tenant built from text, for tests.

use super::build::{CatalogModule, Input, KnownTable, build};
use super::graph::{ColumnGraph, Limits, NodeKind};
use super::impact::{Effect, Impact, impact, target};
use crate::definition::{DecodedDefinition, RawDefinition, RawPart, decode_definition};
use crate::model::{Item, ItemType, ResourceKey};
use base64::Engine;

pub const WS: &str = "11111111-1111-4111-8111-111111111111";

#[derive(Default)]
pub struct Lab {
    pub items: Vec<Item>,
    pub defs: Vec<(ResourceKey, DecodedDefinition)>,
    pub tables: Vec<KnownTable>,
    pub modules: Vec<CatalogModule>,
    pub events: Vec<(String, String)>,
    pub workspaces: Vec<(String, String)>,
}

/// Item IDs are the name padded into a GUID, so tests can write them.
pub fn id(name: &str) -> String {
    let mut hex: String = name.bytes().map(|b| format!("{b:02x}")).collect();
    hex.truncate(12);
    format!("00000000-0000-4000-8000-{hex:0>12}")
}

pub fn key(name: &str) -> ResourceKey {
    ResourceKey {
        workspace_id: WS.into(),
        item_id: id(name),
    }
}

impl Lab {
    pub fn new() -> Self {
        Self {
            workspaces: vec![(WS.into(), "Sales Dev".into())],
            ..Self::default()
        }
    }

    pub fn item(mut self, item_type: ItemType, name: &str) -> Self {
        self.items.push(Item {
            key: key(name),
            item_type,
            display_name: name.into(),
            description: None,
            folder_id: None,
        });
        self
    }

    pub fn lakehouse(self, name: &str) -> Self {
        self.item(ItemType::Lakehouse, name)
    }

    pub fn warehouse(self, name: &str) -> Self {
        self.item(ItemType::Warehouse, name)
    }

    /// `"Silver.dbo.orders"` with its complete column list.
    pub fn table(mut self, name: &str, columns: &str) -> Self {
        let parts: Vec<&str> = name.split('.').collect();
        self.tables.push(KnownTable {
            item: key(parts[0]),
            schema: parts[1].into(),
            name: parts[2].into(),
            columns: columns.split_whitespace().map(str::to_string).collect(),
        });
        self
    }

    pub fn module(mut self, item: &str, name: &str, sql: Option<&str>) -> Self {
        self.modules.push(CatalogModule {
            item: key(item),
            schema: "dbo".into(),
            name: name.into(),
            sql: sql.map(str::to_string),
        });
        self
    }

    pub fn def(mut self, item: &str, parts: &[(&str, &str)]) -> Self {
        let raw = RawDefinition {
            format: None,
            parts: parts
                .iter()
                .map(|(path, text)| RawPart {
                    path: (*path).into(),
                    payload: base64::engine::general_purpose::STANDARD.encode(text),
                    payload_type: "InlineBase64".into(),
                })
                .collect(),
        };
        self.defs
            .push((key(item), decode_definition(&raw, 16 * 1024 * 1024)));
        self
    }

    /// SQL files of a warehouse, one per string.
    pub fn sql(self, item: &str, files: &[&str]) -> Self {
        let named: Vec<(String, &str)> = files
            .iter()
            .enumerate()
            .map(|(i, s)| (format!("m{i}.sql"), *s))
            .collect();
        let parts: Vec<(&str, &str)> = named.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        self.def(item, &parts)
    }

    /// A Python notebook attached to a lakehouse, one cell per string.
    pub fn notebook(self, name: &str, lakehouse: &str, cells: &[&str]) -> Self {
        let mut text = format!(
            "# Fabric notebook source\n\n# METADATA ********************\n\n# META {{\n# META   \"kernel_info\": {{\"name\": \"synapse_pyspark\"}},\n# META   \"dependencies\": {{\"lakehouse\": {{\"default_lakehouse\": \"{}\", \"default_lakehouse_name\": \"{lakehouse}\"}}}}\n# META }}\n",
            id(lakehouse)
        );
        for c in cells {
            text.push_str("\n# CELL ********************\n\n");
            text.push_str(c);
            text.push('\n');
        }
        self.item(ItemType::Notebook, name)
            .def(name, &[("notebook-content.py", &text)])
    }

    pub fn event(mut self, text: &str) -> Self {
        self.events.push(("events.json".into(), text.into()));
        self
    }

    pub fn build(&self) -> ColumnGraph {
        self.build_with(Limits::default())
    }

    pub fn build_with(&self, limits: Limits) -> ColumnGraph {
        let defs: Vec<(ResourceKey, &DecodedDefinition)> =
            self.defs.iter().map(|(k, d)| (k.clone(), d)).collect();
        build(
            &Input {
                items: &self.items,
                workspaces: &self.workspaces,
                definitions: &defs,
                tables: &self.tables,
                modules: &self.modules,
                events: &self.events,
                ..Input::default()
            },
            limits,
            &|| false,
            &mut |_, _| {},
        )
        .expect("not cancelled")
    }
}

fn place(g: &ColumnGraph, node: u32) -> String {
    let n = &g.nodes[node as usize];
    let label = g.dataset_label(n.dataset).replace(" \u{203a} ", ".");
    match n.kind {
        NodeKind::Rows => format!("{label}.(rows)"),
        NodeKind::Measure => format!("{label}.[{}]", n.name),
        _ => format!("{label}.{}", n.name),
    }
}

/// `Silver.dbo.orders.amt > Wh.dbo.v.total aggregation parsed`, sorted.
pub fn links(g: &ColumnGraph) -> Vec<String> {
    let mut out: Vec<String> = g
        .edges
        .iter()
        .map(|e| {
            format!(
                "{} > {} {} {}",
                place(g, e.from),
                place(g, e.to),
                e.usage.id(),
                e.evidence.id()
            )
        })
        .collect();
    out.extend(g.star_passes.iter().map(|s| {
        let except: Vec<&str> = s.except.iter().map(String::as_str).collect();
        format!(
            "{}.* > {} {}{}",
            g.dataset_label(s.from).replace(" \u{203a} ", "."),
            g.dataset_label(s.to).replace(" \u{203a} ", "."),
            s.evidence.id(),
            if except.is_empty() {
                String::new()
            } else {
                format!(" except {}", except.join(" "))
            }
        )
    }));
    out.sort();
    out.dedup();
    out
}

/// Value links into one table, without evidence: `src.col > col usage`.
pub fn into(g: &ColumnGraph, table: &str) -> Vec<String> {
    let mut out: Vec<String> = g
        .edges
        .iter()
        .filter_map(|e| {
            let to = place(g, e.to);
            let column = to.strip_prefix(&format!("{table}."))?;
            Some(format!("{} > {column} {}", place(g, e.from), e.usage.id()))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// `reason: subject`, in order.
pub fn unknowns(g: &ColumnGraph) -> Vec<String> {
    g.unknowns
        .iter()
        .map(|u| format!("{}: {}", u.reason.id(), u.subject))
        .collect()
}

pub fn ask(g: &ColumnGraph, table: &str, column: &str) -> Impact {
    impact(g, &target(g, table, column).expect("one column"))
}

pub fn labels(i: &Impact, effect: Effect) -> Vec<String> {
    i.hits
        .iter()
        .filter(|h| h.effect == effect)
        .map(|h| h.label.replace(" \u{203a} ", "."))
        .collect()
}
