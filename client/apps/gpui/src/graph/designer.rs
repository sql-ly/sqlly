//! Visual graph designer (feature 8).
//!
//! [`GraphDesign`] is the pure editing model: a [`PropertyGraph`] plus the
//! database's tables and keys ([`FkSchema`]), edited through [`DesignOp`]s
//! with undo and live validation. Adding tables, foreign-key edges and link
//! tables reuses the foreign-key generator (`sqlly_intel::graph::fk_generate`)
//! so an element added by hand looks exactly like a generated one.
//!
//! [`GraphDesignerView`] draws the design on the relationship diagram canvas
//! ([`ErDiagramView::new_embedded`]: vertex tables as boxes, edge tables as
//! labelled arrows), with a side panel to edit the selected element and a
//! live script preview. It never runs anything: Open Script hands the SQL to
//! a reviewed editor tab.

// Browser build: swap tokio's channels for the reactor-free shim (same trick
// as `er_diagram`).
#[cfg(target_arch = "wasm32")]
use crate::wasm_tokio as tokio;

use gpui::{
    App, ClipboardItem, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render,
    SharedString, Styled, Window, div, prelude::*, px,
};
use gpui_component::Disableable as _;
use gpui_component::Selectable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use sqlly_intel::graph::GraphGenError;
use sqlly_intel::graph::GraphTarget;
use sqlly_intel::graph::fk_generate::{
    ElementOrigin, FkConstraint, FkGenerateOptions, FkSchema, ScriptOptions, TableRole,
    draft_script, infer_graph, rename_clashing_properties, renames_clashing_properties,
    script_supported,
};
use sqlly_lang::graph::{
    EdgeTable, GraphDialect, ModelIssue, PropertyDef, PropertyGraph, TableRef, VertexTable, name_eq,
};

use crate::app::StatusLevel;
use crate::dialog::{Dialog, DialogFrame};
use crate::er_diagram::{
    ErColumn, ErDiagramEvent, ErDiagramView, ErEdge, ErEmbedded, ErGraph, ErNode,
};
use crate::graph::schema_tree::{GraphDialogEvent, connection_text, graph_title};
use crate::theme::Theme;
use crate::tool_dialog::ToolDialogContext;

// ---------------------------------------------------------------------------
// Pure model
// ---------------------------------------------------------------------------

/// How the script is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptMode {
    /// The graph is built over ordinary tables (generated from foreign keys
    /// or started empty): `CREATE PROPERTY GRAPH`, or on SQL Server / AGE new
    /// node/edge tables plus copy statements.
    Migration,
    /// The graph already exists on the server: SQL/PGQ scripts drop and
    /// recreate the graph definition (data stays in its tables); SQL Server
    /// and AGE get the CREATE script only, for review.
    Replace,
}

/// What the designer opens with.
#[derive(Debug, Clone)]
pub struct DesignerSeed {
    pub graph: PropertyGraph,
    /// `None`: detect from the connection when the catalog loads.
    pub target: Option<GraphTarget>,
    /// `None`: load it when the designer opens.
    pub catalog: Option<FkSchema>,
    pub mode: ScriptMode,
    pub database: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Vertex(String),
    Edge(String),
}

impl Selection {
    pub fn alias(&self) -> &str {
        match self {
            Selection::Vertex(a) | Selection::Edge(a) => a,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignOp {
    RenameGraph(String),
    RenameElement {
        from: Selection,
        to: String,
    },
    RenameLabel {
        element: Selection,
        to: String,
    },
    SetProperty {
        element: Selection,
        name: String,
        on: bool,
    },
    ReverseEdge(String),
    Remove(Selection),
    AddVertexTable(TableRef),
    AddForeignKeyEdge {
        table: TableRef,
        constraint: String,
    },
    AddLinkTableEdge(TableRef),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesignError {
    UnknownElement,
    EmptyName,
    DuplicateAlias(String),
    /// The catalog does not know the table or key (or it was not loaded).
    NotInCatalog,
    /// Nothing changed.
    NoChange,
}

/// A foreign key the designer can add as an edge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignKeyChoice {
    pub table: TableRef,
    pub constraint: FkConstraint,
}

#[derive(Debug, Clone, Default)]
pub struct GraphDesign {
    pub graph: PropertyGraph,
    pub catalog: Option<FkSchema>,
    undo: Vec<PropertyGraph>,
}

fn same_table(a: &TableRef, b: &TableRef) -> bool {
    name_eq(&a.name, &b.name)
        && match (&a.schema, &b.schema) {
            (Some(x), Some(y)) => name_eq(x, y),
            (None, None) => true,
            _ => false,
        }
}

fn unique(taken: &[&str], base: &str, sep: &str) -> String {
    if !taken.iter().any(|t| name_eq(t, base)) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}{sep}{n}"))
        .find(|c| !taken.iter().any(|t| name_eq(t, c)))
        .expect("an unused suffix exists")
}

impl GraphDesign {
    pub fn new(graph: PropertyGraph, catalog: Option<FkSchema>) -> Self {
        Self {
            graph,
            catalog,
            undo: Vec::new(),
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        match self.undo.pop() {
            Some(g) => {
                self.graph = g;
                true
            }
            None => false,
        }
    }

    pub fn issues(&self) -> Vec<ModelIssue> {
        self.graph.validate()
    }

    fn aliases(&self) -> Vec<&str> {
        self.graph
            .vertex_tables
            .iter()
            .map(|v| v.alias.as_str())
            .chain(self.graph.edge_tables.iter().map(|e| e.alias.as_str()))
            .collect()
    }

    pub fn exists(&self, s: &Selection) -> bool {
        match s {
            Selection::Vertex(a) => self.graph.vertex(a).is_some(),
            Selection::Edge(a) => self.graph.edge(a).is_some(),
        }
    }

    fn labels_mut(&mut self, s: &Selection) -> Option<&mut Vec<sqlly_lang::graph::LabelDef>> {
        match s {
            Selection::Vertex(a) => self
                .graph
                .vertex_tables
                .iter_mut()
                .find(|v| name_eq(&v.alias, a))
                .map(|v| &mut v.labels),
            Selection::Edge(a) => self
                .graph
                .edge_tables
                .iter_mut()
                .find(|e| name_eq(&e.alias, a))
                .map(|e| &mut e.labels),
        }
    }

    fn table_of(&self, s: &Selection) -> Option<&TableRef> {
        match s {
            Selection::Vertex(a) => self.graph.vertex(a).map(|v| &v.table),
            Selection::Edge(a) => self.graph.edge(a).map(|e| &e.table),
        }
    }

    /// Apply one edit; on success the previous graph goes on the undo stack.
    pub fn apply(&mut self, op: DesignOp) -> Result<Option<Selection>, DesignError> {
        let before = self.graph.clone();
        let result = self.apply_inner(op);
        match result {
            Ok(sel) if self.graph != before => {
                self.undo.push(before);
                Ok(sel)
            }
            Ok(_) => Err(DesignError::NoChange),
            Err(e) => {
                self.graph = before;
                Err(e)
            }
        }
    }

    fn apply_inner(&mut self, op: DesignOp) -> Result<Option<Selection>, DesignError> {
        match op {
            DesignOp::RenameGraph(name) => {
                let name = name.trim();
                if name.is_empty() {
                    return Err(DesignError::EmptyName);
                }
                self.graph.name = name.to_string();
                Ok(None)
            }
            DesignOp::RenameElement { from, to } => {
                let to = to.trim().to_string();
                if to.is_empty() {
                    return Err(DesignError::EmptyName);
                }
                if !self.exists(&from) {
                    return Err(DesignError::UnknownElement);
                }
                if !name_eq(from.alias(), &to) && self.aliases().iter().any(|a| name_eq(a, &to)) {
                    return Err(DesignError::DuplicateAlias(to));
                }
                match &from {
                    Selection::Vertex(old) => {
                        for v in &mut self.graph.vertex_tables {
                            if name_eq(&v.alias, old) {
                                v.alias = to.clone();
                            }
                        }
                        for e in &mut self.graph.edge_tables {
                            for c in &mut e.connections {
                                for end in [&mut c.source, &mut c.destination] {
                                    if name_eq(&end.vertex, old) {
                                        end.vertex = to.clone();
                                    }
                                }
                            }
                        }
                        Ok(Some(Selection::Vertex(to)))
                    }
                    Selection::Edge(old) => {
                        for e in &mut self.graph.edge_tables {
                            if name_eq(&e.alias, old) {
                                e.alias = to.clone();
                            }
                        }
                        Ok(Some(Selection::Edge(to)))
                    }
                }
            }
            DesignOp::RenameLabel { element, to } => {
                let to = to.trim().to_string();
                if to.is_empty() {
                    return Err(DesignError::EmptyName);
                }
                let labels = self
                    .labels_mut(&element)
                    .ok_or(DesignError::UnknownElement)?;
                match labels.first_mut() {
                    Some(l) => l.name = to,
                    None => labels.push(sqlly_lang::graph::LabelDef::new(&to, &[])),
                }
                Ok(Some(element))
            }
            DesignOp::SetProperty { element, name, on } => {
                let data_type = self
                    .table_of(&element)
                    .and_then(|t| self.catalog.as_ref()?.table(t))
                    .and_then(|t| {
                        t.columns
                            .iter()
                            .find(|c| name_eq(&c.name, &name))
                            .and_then(|c| c.data_type.clone())
                    });
                let order = self.property_choices(&element);
                let labels = self
                    .labels_mut(&element)
                    .ok_or(DesignError::UnknownElement)?;
                if labels.is_empty() {
                    labels.push(sqlly_lang::graph::LabelDef::new(element.alias(), &[]));
                }
                let props = &mut labels[0].properties;
                let has = props.iter().any(|p| name_eq(&p.name, &name));
                if on && !has {
                    // Keep the table's column order.
                    let rank = |n: &str| {
                        order
                            .iter()
                            .position(|(c, _)| name_eq(c, n))
                            .unwrap_or(usize::MAX)
                    };
                    let at = props
                        .iter()
                        .position(|p| rank(&p.name) > rank(&name))
                        .unwrap_or(props.len());
                    props.insert(
                        at,
                        PropertyDef {
                            name,
                            expression: None,
                            data_type,
                        },
                    );
                } else if !on && has {
                    props.retain(|p| !name_eq(&p.name, &name));
                }
                Ok(Some(element))
            }
            DesignOp::ReverseEdge(alias) => {
                let e = self
                    .graph
                    .edge_tables
                    .iter_mut()
                    .find(|e| name_eq(&e.alias, &alias))
                    .ok_or(DesignError::UnknownElement)?;
                for c in &mut e.connections {
                    std::mem::swap(&mut c.source, &mut c.destination);
                }
                Ok(Some(Selection::Edge(alias)))
            }
            DesignOp::Remove(sel) => {
                if !self.exists(&sel) {
                    return Err(DesignError::UnknownElement);
                }
                match &sel {
                    Selection::Vertex(a) => {
                        self.graph.vertex_tables.retain(|v| !name_eq(&v.alias, a));
                        // Edges lose the connections that touched it; an edge
                        // left with none is removed with it.
                        self.graph.edge_tables.retain_mut(|e| {
                            if e.connections.is_empty() {
                                return true;
                            }
                            e.connections.retain(|c| {
                                !name_eq(&c.source.vertex, a) && !name_eq(&c.destination.vertex, a)
                            });
                            !e.connections.is_empty()
                        });
                    }
                    Selection::Edge(a) => {
                        self.graph.edge_tables.retain(|e| !name_eq(&e.alias, a));
                    }
                }
                Ok(None)
            }
            DesignOp::AddVertexTable(table) => {
                let catalog = self.catalog.as_ref().ok_or(DesignError::NotInCatalog)?;
                let draft = infer_graph(
                    catalog,
                    &FkGenerateOptions {
                        include: Some(vec![table.clone()]),
                        overrides: vec![(table.clone(), TableRole::Vertex)],
                        detect_junctions: false,
                        ..FkGenerateOptions::default()
                    },
                );
                let mut v = draft
                    .graph
                    .vertex_tables
                    .into_iter()
                    .next()
                    .ok_or(DesignError::NotInCatalog)?;
                let taken = self.aliases();
                v.alias = unique(&taken, &v.alias, "_");
                let labels: Vec<&str> = self.graph.vertex_labels();
                if let Some(l) = v.labels.first_mut() {
                    l.name = unique(&labels, &l.name, "");
                }
                let alias = v.alias.clone();
                self.graph.vertex_tables.push(v);
                Ok(Some(Selection::Vertex(alias)))
            }
            DesignOp::AddForeignKeyEdge { table, constraint } => {
                let fk = self
                    .available_foreign_keys()
                    .into_iter()
                    .find(|c| same_table(&c.table, &table) && c.constraint.name == constraint)
                    .ok_or(DesignError::NotInCatalog)?;
                let catalog = self.catalog.as_ref().ok_or(DesignError::NotInCatalog)?;
                let draft = infer_graph(
                    catalog,
                    &FkGenerateOptions {
                        include: Some(vec![table.clone(), fk.constraint.references.clone()]),
                        overrides: vec![
                            (table.clone(), TableRole::Vertex),
                            (fk.constraint.references.clone(), TableRole::Vertex),
                        ],
                        detect_junctions: false,
                        ..FkGenerateOptions::default()
                    },
                );
                let alias = draft
                    .origins
                    .iter()
                    .find_map(|o| match o {
                        ElementOrigin::ForeignKeyEdge {
                            alias,
                            constraint: c,
                            ..
                        } if *c == constraint => Some(alias.clone()),
                        _ => None,
                    })
                    .ok_or(DesignError::NotInCatalog)?;
                let edge = draft
                    .graph
                    .edge(&alias)
                    .cloned()
                    .ok_or(DesignError::NotInCatalog)?;
                self.merge_edge(edge, &draft.graph)
            }
            DesignOp::AddLinkTableEdge(table) => {
                let catalog = self.catalog.as_ref().ok_or(DesignError::NotInCatalog)?;
                let t = catalog.table(&table).ok_or(DesignError::NotInCatalog)?;
                let mut include = vec![table.clone()];
                let mut overrides = vec![(table.clone(), TableRole::Edge)];
                for k in &t.foreign_keys {
                    include.push(k.references.clone());
                    overrides.push((k.references.clone(), TableRole::Vertex));
                }
                let draft = infer_graph(
                    catalog,
                    &FkGenerateOptions {
                        include: Some(include),
                        overrides,
                        ..FkGenerateOptions::default()
                    },
                );
                let edge = draft
                    .graph
                    .edge_tables
                    .iter()
                    .find(|e| same_table(&e.table, &table) && e.connections.len() == 1)
                    .filter(|_| {
                        !draft
                            .graph
                            .vertex_tables
                            .iter()
                            .any(|v| same_table(&v.table, &table))
                    })
                    .cloned()
                    .ok_or(DesignError::NotInCatalog)?;
                self.merge_edge(edge, &draft.graph)
            }
        }
    }

    /// Add an edge built against `source_graph`'s vertex aliases, remapping
    /// its endpoints onto this design's vertex tables (by table).
    fn merge_edge(
        &mut self,
        mut edge: EdgeTable,
        source_graph: &PropertyGraph,
    ) -> Result<Option<Selection>, DesignError> {
        for c in &mut edge.connections {
            for end in [&mut c.source, &mut c.destination] {
                let table = source_graph
                    .vertex(&end.vertex)
                    .map(|v| v.table.clone())
                    .ok_or(DesignError::NotInCatalog)?;
                let here = self
                    .graph
                    .vertex_tables
                    .iter()
                    .find(|v| same_table(&v.table, &table))
                    .ok_or(DesignError::NotInCatalog)?;
                end.vertex = here.alias.clone();
            }
        }
        let taken = self.aliases();
        edge.alias = unique(&taken, &edge.alias, "_");
        let vertex_labels = self.graph.vertex_labels();
        if let Some(l) = edge.labels.first_mut()
            && vertex_labels.iter().any(|v| name_eq(v, &l.name))
        {
            l.name = format!("Has{}", l.name);
        }
        let alias = edge.alias.clone();
        self.graph.edge_tables.push(edge);
        Ok(Some(Selection::Edge(alias)))
    }

    /// Catalog tables with a primary key not yet used as a vertex table.
    pub fn available_tables(&self) -> Vec<TableRef> {
        let Some(catalog) = &self.catalog else {
            return Vec::new();
        };
        catalog
            .tables
            .iter()
            .filter(|t| !t.primary_key.is_empty())
            .filter(|t| {
                !self
                    .graph
                    .vertex_tables
                    .iter()
                    .any(|v| same_table(&v.table, &t.table))
            })
            .map(|t| t.table.clone())
            .collect()
    }

    fn vertex_for_table(&self, t: &TableRef) -> Option<&VertexTable> {
        self.graph
            .vertex_tables
            .iter()
            .find(|v| same_table(&v.table, t))
    }

    /// Foreign keys between two vertex tables that no edge uses yet.
    pub fn available_foreign_keys(&self) -> Vec<ForeignKeyChoice> {
        let Some(catalog) = &self.catalog else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for t in &catalog.tables {
            if self.vertex_for_table(&t.table).is_none() {
                continue;
            }
            for k in &t.foreign_keys {
                if self.vertex_for_table(&k.references).is_none() {
                    continue;
                }
                let used = self.graph.edge_tables.iter().any(|e| {
                    same_table(&e.table, &t.table)
                        && e.connections.iter().any(|c| {
                            c.destination.edge_columns.len() == k.columns.len()
                                && c.destination
                                    .edge_columns
                                    .iter()
                                    .zip(&k.columns)
                                    .all(|(a, b)| name_eq(a, b))
                        })
                });
                if !used {
                    out.push(ForeignKeyChoice {
                        table: t.table.clone(),
                        constraint: k.clone(),
                    });
                }
            }
        }
        out
    }

    /// Tables with exactly two foreign keys to vertex tables that are not
    /// edges (or vertices) yet: candidates for a link-table edge.
    pub fn available_link_tables(&self) -> Vec<TableRef> {
        let Some(catalog) = &self.catalog else {
            return Vec::new();
        };
        catalog
            .tables
            .iter()
            .filter(|t| t.foreign_keys.len() == 2)
            .filter(|t| {
                t.foreign_keys
                    .iter()
                    .all(|k| self.vertex_for_table(&k.references).is_some())
            })
            .filter(|t| self.vertex_for_table(&t.table).is_none())
            .filter(|t| {
                !self
                    .graph
                    .edge_tables
                    .iter()
                    .any(|e| same_table(&e.table, &t.table))
            })
            .map(|t| t.table.clone())
            .collect()
    }

    /// Every property the element could expose (its table's columns, else
    /// its current properties) and whether it does.
    pub fn property_choices(&self, s: &Selection) -> Vec<(String, bool)> {
        let current: Vec<&PropertyDef> = match s {
            Selection::Vertex(a) => self
                .graph
                .vertex(a)
                .map(|v| v.labels.iter().flat_map(|l| &l.properties).collect())
                .unwrap_or_default(),
            Selection::Edge(a) => self
                .graph
                .edge(a)
                .map(|e| e.labels.iter().flat_map(|l| &l.properties).collect())
                .unwrap_or_default(),
        };
        let has = |n: &str| current.iter().any(|p| name_eq(&p.name, n));
        let columns: Vec<String> = self
            .table_of(s)
            .and_then(|t| self.catalog.as_ref()?.table(t))
            .map(|t| t.columns.iter().map(|c| c.name.clone()).collect())
            .unwrap_or_default();
        let mut out: Vec<(String, bool)> = columns.iter().map(|c| (c.clone(), has(c))).collect();
        for p in current {
            if !out.iter().any(|(n, _)| name_eq(n, &p.name)) {
                out.push((p.name.clone(), true));
            }
        }
        out
    }

    /// The canvas graph: vertex tables as boxes (properties as rows, keys
    /// emphasised), edge tables as arrows named by their label. Returns the
    /// vertex alias for each box.
    pub fn to_er(&self) -> (ErGraph, Vec<String>) {
        let mut nodes = Vec::new();
        let mut aliases = Vec::new();
        for v in &self.graph.vertex_tables {
            let label = v.labels.first().map(|l| l.name.as_str()).unwrap_or("");
            let title = if label.is_empty() || name_eq(label, &v.alias) {
                v.alias.clone()
            } else {
                format!("{} : {label}", v.alias)
            };
            nodes.push(ErNode {
                schema: String::new(),
                table: title,
                columns_in_keys: v.key.clone(),
                columns: v
                    .labels
                    .iter()
                    .flat_map(|l| &l.properties)
                    .map(|p| ErColumn {
                        name: p.name.clone(),
                        data_type: p.data_type.clone().unwrap_or_default(),
                        nullable: None,
                        in_key: v.key.iter().any(|k| name_eq(k, &p.name)),
                    })
                    .collect(),
            });
            aliases.push(v.alias.clone());
        }
        let index = |alias: &str| aliases.iter().position(|a| name_eq(a, alias));
        let mut edges = Vec::new();
        for e in &self.graph.edge_tables {
            let label = e
                .labels
                .first()
                .map(|l| l.name.clone())
                .unwrap_or_else(|| e.alias.clone());
            for c in &e.connections {
                if let (Some(from), Some(to)) =
                    (index(&c.source.vertex), index(&c.destination.vertex))
                {
                    edges.push(ErEdge {
                        from,
                        to,
                        label: label.clone(),
                        pairs: c
                            .source
                            .edge_columns
                            .iter()
                            .cloned()
                            .zip(c.destination.edge_columns.iter().cloned())
                            .collect(),
                    });
                }
            }
        }
        let total_relationships = edges.len();
        (
            ErGraph {
                total_tables: nodes.len(),
                nodes,
                edges,
                truncated: false,
                total_relationships,
            },
            aliases,
        )
    }

    /// The reviewable script for `target`.
    pub fn script(
        &self,
        target: GraphTarget,
        mode: ScriptMode,
        opts: &ScriptOptions,
    ) -> Result<String, GraphGenError> {
        match mode {
            ScriptMode::Migration => draft_script(target, &self.graph, opts),
            ScriptMode::Replace => {
                if let Some(issue) = self.graph.validate().first() {
                    return Err(GraphGenError::InvalidModel(format!("{issue:?}")));
                }
                let engine = sqlly_intel::graph::graph_engine(target);
                let graph = match target {
                    GraphTarget::Native(d) if renames_clashing_properties(d) => {
                        rename_clashing_properties(&self.graph, |s| engine.quote_ident(s))
                    }
                    _ => self.graph.clone(),
                };
                let create = engine.create_graph_ddl(&graph)?;
                let create = create.trim_end().trim_end_matches(';');
                match target {
                    GraphTarget::Native(d) if d.is_sql_pgq() => {
                        let drop = engine.drop_graph_ddl(&self.graph)?;
                        Ok(format!("{drop};\n{create};\n"))
                    }
                    GraphTarget::Native(GraphDialect::SqlServer | GraphDialect::PgAge) => {
                        Ok(format!("{create};\n"))
                    }
                    _ => Err(GraphGenError::Unsupported),
                }
            }
        }
    }
}

/// i18n text for a design error.
fn design_error_text(e: &DesignError) -> String {
    match e {
        DesignError::UnknownElement => crate::localization::text("graph.designer.error.unknown"),
        DesignError::EmptyName => crate::localization::text("graph.designer.error.empty_name"),
        DesignError::DuplicateAlias(alias) => {
            crate::localization::format("graph.designer.error.duplicate", &[("name", alias)])
        }
        DesignError::NotInCatalog => {
            crate::localization::text("graph.designer.error.not_in_catalog")
        }
        DesignError::NoChange => String::new(),
    }
}

/// Shared wording for the designer and the generate review (one key, one
/// helper).
pub(crate) fn catalog_failed_text(error: &str) -> String {
    crate::localization::format("graph.designer.catalog_failed", &[("error", error)])
}

pub(crate) fn graph_name_label() -> String {
    crate::localization::text("graph.designer.graph_name")
}

pub(crate) fn copy_script_label() -> String {
    crate::localization::text("graph.designer.copy_script")
}

pub(crate) fn open_script_label() -> String {
    crate::localization::text("graph.designer.open_script")
}

/// i18n text for a validation issue.
pub(crate) fn issue_text(issue: &ModelIssue) -> String {
    match issue {
        ModelIssue::DuplicateElementAlias(a) => {
            crate::localization::format("graph.designer.issue.duplicate_alias", &[("name", a)])
        }
        ModelIssue::UnknownEndpointVertex { edge, vertex } => crate::localization::format(
            "graph.designer.issue.unknown_endpoint",
            &[("edge", edge), ("vertex", vertex)],
        ),
        ModelIssue::EndpointKeyArity { edge, vertex } => crate::localization::format(
            "graph.designer.issue.key_arity",
            &[("edge", edge), ("vertex", vertex)],
        ),
        ModelIssue::ElementWithoutLabel(a) => {
            crate::localization::format("graph.designer.issue.no_label", &[("name", a)])
        }
    }
}

// ---------------------------------------------------------------------------
// View
// ---------------------------------------------------------------------------

pub struct GraphDesignerView {
    context: ToolDialogContext,
    database: String,
    frame: DialogFrame,
    design: GraphDesign,
    target: Option<GraphTarget>,
    mode: ScriptMode,
    script_opts: ScriptOptions,
    selected: Option<Selection>,
    diagram: Entity<ErDiagramView>,
    /// Vertex alias per canvas box, parallel to the canvas graph's nodes.
    node_aliases: Vec<String>,
    node_titles: Vec<String>,
    name_input: Entity<InputState>,
    alias_input: Entity<InputState>,
    label_input: Entity<InputState>,
    catalog_loading: bool,
    catalog_error: Option<String>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<gpui::Subscription>,
}

impl EventEmitter<GraphDialogEvent> for GraphDesignerView {}

impl GraphDesignerView {
    pub fn new(
        context: ToolDialogContext,
        seed: DesignerSeed,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let design = GraphDesign::new(seed.graph, seed.catalog);
        let (er, node_aliases) = design.to_er();
        let node_titles = er.nodes.iter().map(|n| n.table.clone()).collect();
        let embedded = ErEmbedded {
            title: String::new(),
            legend: crate::localization::text("graph.designer.legend"),
            empty_text: crate::localization::text("graph.designer.empty"),
            objects: false,
        };
        let diagram =
            cx.new(|cx| ErDiagramView::new_embedded(context.clone(), embedded, er, window, cx));
        let name_input =
            cx.new(|cx| InputState::new(window, cx).default_value(design.graph.name.clone()));
        let alias_input = cx.new(|cx| InputState::new(window, cx));
        let label_input = cx.new(|cx| InputState::new(window, cx));
        let mut subs = vec![cx.subscribe_in(
            &diagram,
            window,
            |this: &mut Self, _, event: &ErDiagramEvent, window, cx| {
                this.on_diagram_event(event, window, cx)
            },
        )];
        let commit = |field: Field| {
            move |this: &mut Self,
                  _: &Entity<InputState>,
                  event: &InputEvent,
                  window: &mut Window,
                  cx: &mut gpui::Context<Self>| {
                if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                    this.commit_field(field, window, cx);
                }
            }
        };
        subs.push(cx.subscribe_in(&name_input, window, commit(Field::Name)));
        subs.push(cx.subscribe_in(&alias_input, window, commit(Field::Alias)));
        subs.push(cx.subscribe_in(&label_input, window, commit(Field::Label)));
        let needs_catalog = design.catalog.is_none() || seed.target.is_none();
        let mut this = Self {
            context,
            database: seed.database,
            frame: DialogFrame::new(Theme::scaled(1120.0), Theme::scaled(720.0)),
            target: seed
                .target
                .or_else(|| design.graph.dialect.map(GraphTarget::Native)),
            design,
            mode: seed.mode,
            script_opts: ScriptOptions::default(),
            selected: None,
            diagram,
            node_aliases,
            node_titles,
            name_input,
            alias_input,
            label_input,
            catalog_loading: false,
            catalog_error: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: subs,
        };
        if needs_catalog {
            this.load_catalog(cx);
        }
        this
    }

    fn load_catalog(&mut self, cx: &mut gpui::Context<Self>) {
        self.catalog_loading = true;
        let services = self.context.services.clone();
        let profile = self.context.profile.clone();
        let database = self.database.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        cx.background_spawn(async move {
            crate::tokio_handle()
                .spawn(async move {
                    let outcome =
                        crate::graph::fk_generate_dialog::load_catalog(services, profile, database)
                            .await;
                    let _ = tx.send(outcome).await;
                })
                .await
                .ok();
        })
        .detach();
        let weak = cx.weak_entity();
        let async_cx = cx.to_async();
        cx.spawn(async move |_this, _cx| {
            if let Some(outcome) = rx.recv().await {
                let mut cx = async_cx.clone();
                weak.update(&mut cx, |this, cx| {
                    this.catalog_loading = false;
                    match outcome {
                        Ok(bundle) => {
                            if this.target.is_none() {
                                this.target =
                                    bundle.graph_profile.primary().map(GraphTarget::Native);
                            }
                            if this.design.catalog.is_none() {
                                this.design.catalog = Some(bundle.schema);
                            }
                        }
                        Err(e) => this.catalog_error = Some(e),
                    }
                    cx.notify();
                })
                .ok();
            }
        })
        .detach();
    }

    fn on_diagram_event(
        &mut self,
        event: &ErDiagramEvent,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        match event {
            ErDiagramEvent::RevealObject { name, .. } => {
                if let Some(i) = self.node_titles.iter().position(|t| t == name)
                    && let Some(alias) = self.node_aliases.get(i).cloned()
                {
                    self.select(Some(Selection::Vertex(alias)), window, cx);
                }
            }
            ErDiagramEvent::Status { level, message } => cx.emit(GraphDialogEvent::Status {
                level: *level,
                message: message.clone(),
            }),
            ErDiagramEvent::Close => cx.emit(GraphDialogEvent::Close),
            ErDiagramEvent::ScriptToEditor { .. } | ErDiagramEvent::PopOut { .. } => {}
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Field {
    Name,
    Alias,
    Label,
}

impl GraphDesignerView {
    fn select(
        &mut self,
        sel: Option<Selection>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.selected = sel.filter(|s| self.design.exists(s));
        self.sync_inputs(window, cx);
        let highlight = match &self.selected {
            Some(Selection::Vertex(a)) => self
                .node_aliases
                .iter()
                .position(|x| name_eq(x, a))
                .and_then(|i| self.node_titles.get(i).cloned()),
            _ => None,
        };
        self.diagram.update(cx, |d, cx| {
            d.set_highlight(highlight.as_deref().map(|t| ("", t)), cx)
        });
        cx.notify();
    }

    fn sync_inputs(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let (alias, label) = match &self.selected {
            Some(Selection::Vertex(a)) => match self.design.graph.vertex(a) {
                Some(v) => (
                    v.alias.clone(),
                    v.labels.first().map(|l| l.name.clone()).unwrap_or_default(),
                ),
                None => Default::default(),
            },
            Some(Selection::Edge(a)) => match self.design.graph.edge(a) {
                Some(e) => (
                    e.alias.clone(),
                    e.labels.first().map(|l| l.name.clone()).unwrap_or_default(),
                ),
                None => Default::default(),
            },
            None => Default::default(),
        };
        let name = self.design.graph.name.clone();
        self.name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        self.alias_input
            .update(cx, |s, cx| s.set_value(alias, window, cx));
        self.label_input
            .update(cx, |s, cx| s.set_value(label, window, cx));
    }

    fn commit_field(&mut self, field: Field, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let op = match field {
            Field::Name => {
                let v = self.name_input.read(cx).value().to_string();
                if v == self.design.graph.name {
                    return;
                }
                DesignOp::RenameGraph(v)
            }
            Field::Alias => {
                let Some(sel) = self.selected.clone() else {
                    return;
                };
                let v = self.alias_input.read(cx).value().to_string();
                if v == sel.alias() {
                    return;
                }
                DesignOp::RenameElement { from: sel, to: v }
            }
            Field::Label => {
                let Some(sel) = self.selected.clone() else {
                    return;
                };
                DesignOp::RenameLabel {
                    element: sel,
                    to: self.label_input.read(cx).value().to_string(),
                }
            }
        };
        self.apply(op, window, cx);
    }

    fn apply(&mut self, op: DesignOp, window: &mut Window, cx: &mut gpui::Context<Self>) {
        let removed = matches!(op, DesignOp::Remove(_));
        match self.design.apply(op) {
            Ok(sel) => {
                self.refresh_diagram(cx);
                let next = if removed {
                    None
                } else {
                    sel.or(self.selected.clone())
                };
                self.select(next, window, cx);
            }
            Err(DesignError::NoChange) => {}
            Err(e) => {
                cx.emit(GraphDialogEvent::Status {
                    level: StatusLevel::Error,
                    message: design_error_text(&e),
                });
                // Put the inputs back to what the design holds.
                self.sync_inputs(window, cx);
            }
        }
    }

    fn undo(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        if self.design.undo() {
            self.refresh_diagram(cx);
            let sel = self.selected.clone();
            self.select(sel, window, cx);
        }
    }

    fn refresh_diagram(&mut self, cx: &mut gpui::Context<Self>) {
        let (er, aliases) = self.design.to_er();
        self.node_titles = er.nodes.iter().map(|n| n.table.clone()).collect();
        self.node_aliases = aliases;
        self.diagram
            .update(cx, |d, cx| d.set_embedded_graph(er, cx));
    }

    fn script(&self) -> Result<String, String> {
        let Some(target) = self.target else {
            return Err(crate::localization::text(
                "graph.capability.reason_not_detected",
            ));
        };
        if self.mode == ScriptMode::Migration && !script_supported(target) {
            return Err(crate::localization::text("graph.designer.no_script"));
        }
        self.design
            .script(target, self.mode, &self.script_opts)
            .map_err(|e| match e {
                GraphGenError::InvalidModel(_) => {
                    crate::localization::text("graph.designer.invalid")
                }
                GraphGenError::Unsupported => crate::localization::text("graph.designer.no_script"),
                other => other.to_string(),
            })
    }

    fn open_script(&mut self, cx: &mut gpui::Context<Self>) {
        match self.script() {
            Ok(sql) => {
                let mut profile = self.context.profile.clone();
                if !self.database.is_empty() {
                    profile.database = Some(self.database.clone());
                }
                cx.emit(GraphDialogEvent::ScriptToEditor {
                    sql,
                    profile: Box::new(profile),
                });
            }
            Err(message) => cx.emit(GraphDialogEvent::Status {
                level: StatusLevel::Error,
                message,
            }),
        }
    }

    fn copy_script(&mut self, cx: &mut gpui::Context<Self>) {
        if let Ok(sql) = self.script() {
            cx.write_to_clipboard(ClipboardItem::new_string(sql));
            cx.emit(GraphDialogEvent::Status {
                level: StatusLevel::Success,
                message: crate::localization::text("graph.designer.copied"),
            });
        }
    }

    fn title(&self) -> String {
        crate::localization::format(
            "graph.designer.title",
            &[("graph", &graph_title(&self.design.graph))],
        )
    }

    fn target_text(&self) -> String {
        match self.target {
            Some(GraphTarget::Native(d)) => d.display_name().to_string(),
            _ if self.catalog_loading => crate::localization::text("graph.designer.detecting"),
            _ => crate::localization::text("graph.capability.reason_not_detected"),
        }
    }

    fn render_add_menu(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let entity = cx.entity();
        let tables = self.design.available_tables();
        let fks = self.design.available_foreign_keys();
        let links = self.design.available_link_tables();
        let any = !(tables.is_empty() && fks.is_empty() && links.is_empty());
        let menu_entity = entity.clone();
        div()
            .flex()
            .flex_row()
            .gap(px(s(6.0)))
            .child(
                Button::new("graph-designer-add")
                    .small()
                    .label(crate::localization::text("graph.designer.add"))
                    .disabled(!any)
                    .dropdown_menu(move |mut menu, _window, _cx| {
                        for t in &tables {
                            let e = menu_entity.clone();
                            let t = t.clone();
                            menu = menu.item(
                                PopupMenuItem::new(crate::localization::format(
                                    "graph.designer.add_vertex",
                                    &[("table", &t.display())],
                                ))
                                .on_click(
                                    move |_ev, window, app| {
                                        let t = t.clone();
                                        e.update(app, |this, cx| {
                                            this.apply(DesignOp::AddVertexTable(t), window, cx)
                                        });
                                    },
                                ),
                            );
                        }
                        if !tables.is_empty() && !(fks.is_empty() && links.is_empty()) {
                            menu = menu.separator();
                        }
                        for c in &fks {
                            let e = menu_entity.clone();
                            let (table, constraint) = (c.table.clone(), c.constraint.name.clone());
                            menu = menu.item(
                                PopupMenuItem::new(crate::localization::format(
                                    "graph.designer.add_foreign_key",
                                    &[
                                        ("table", &c.table.display()),
                                        ("columns", &c.constraint.columns.join(", ")),
                                        ("references", &c.constraint.references.display()),
                                    ],
                                ))
                                .on_click(
                                    move |_ev, window, app| {
                                        let op = DesignOp::AddForeignKeyEdge {
                                            table: table.clone(),
                                            constraint: constraint.clone(),
                                        };
                                        e.update(app, |this, cx| this.apply(op, window, cx));
                                    },
                                ),
                            );
                        }
                        for t in &links {
                            let e = menu_entity.clone();
                            let t = t.clone();
                            menu = menu.item(
                                PopupMenuItem::new(crate::localization::format(
                                    "graph.designer.add_link_table",
                                    &[("table", &t.display())],
                                ))
                                .on_click(
                                    move |_ev, window, app| {
                                        let t = t.clone();
                                        e.update(app, |this, cx| {
                                            this.apply(DesignOp::AddLinkTableEdge(t), window, cx)
                                        });
                                    },
                                ),
                            );
                        }
                        menu
                    }),
            )
            .when(self.catalog_loading, |row| {
                row.child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text("graph.designer.loading_catalog")),
                )
            })
            .into_any_element()
    }

    fn render_elements(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let mut list = div().flex().flex_col().gap(px(s(2.0)));
        let heading = |key: &str| {
            div()
                .mt(px(s(6.0)))
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(key))
        };
        list = list.child(heading("graph.schema_tree.vertex_tables"));
        for (i, v) in self.design.graph.vertex_tables.iter().enumerate() {
            let sel = Selection::Vertex(v.alias.clone());
            let label = v.labels.first().map(|l| l.name.clone()).unwrap_or_default();
            let selected = self.selected.as_ref() == Some(&sel);
            list = list.child(
                Button::new(SharedString::from(format!("graph-designer-v-{i}")))
                    .small()
                    .ghost()
                    .selected(selected)
                    .label(format!("{}  ({label})", v.alias))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(Some(sel.clone()), window, cx)
                    })),
            );
        }
        list = list.child(heading("graph.schema_tree.edge_tables"));
        for (i, e) in self.design.graph.edge_tables.iter().enumerate() {
            let sel = Selection::Edge(e.alias.clone());
            let label = e.labels.first().map(|l| l.name.clone()).unwrap_or_default();
            let selected = self.selected.as_ref() == Some(&sel);
            list = list.child(
                Button::new(SharedString::from(format!("graph-designer-e-{i}")))
                    .small()
                    .ghost()
                    .selected(selected)
                    .label(format!("{}  ({label}: {})", e.alias, connection_text(e)))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select(Some(sel.clone()), window, cx)
                    })),
            );
        }
        list.into_any_element()
    }

    fn render_inspector(&self, cx: &mut gpui::Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let Some(sel) = self.selected.clone() else {
            return div()
                .text_color(Theme::text_dim())
                .child(crate::localization::text("graph.designer.select_hint"))
                .into_any_element();
        };
        let field = |key: &str, input: &Entity<InputState>| {
            div()
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text(key)),
                )
                .child(Input::new(input).small())
        };
        let mut props = div().flex().flex_col().gap(px(s(4.0)));
        for (i, (name, on)) in self.design.property_choices(&sel).into_iter().enumerate() {
            let element = sel.clone();
            props = props.child(
                Checkbox::new(SharedString::from(format!("graph-designer-p-{i}")))
                    .label(name.clone())
                    .checked(on)
                    .on_click(cx.listener(move |this, _new: &bool, window, cx| {
                        this.apply(
                            DesignOp::SetProperty {
                                element: element.clone(),
                                name: name.clone(),
                                on: !on,
                            },
                            window,
                            cx,
                        )
                    })),
            );
        }
        let is_edge = matches!(sel, Selection::Edge(_));
        let remove = sel.clone();
        let reverse = sel.alias().to_string();
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(field("graph.designer.alias", &self.alias_input))
            .child(field("graph.designer.label", &self.label_input))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("graph.designer.properties")),
            )
            .child(props)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(6.0)))
                    .when(is_edge, |row| {
                        row.child(
                            Button::new("graph-designer-reverse")
                                .small()
                                .label(crate::localization::text("graph.designer.reverse"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.apply(DesignOp::ReverseEdge(reverse.clone()), window, cx)
                                })),
                        )
                    })
                    .child(
                        Button::new("graph-designer-remove")
                            .small()
                            .danger()
                            .label(crate::localization::text("graph.designer.remove"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.apply(DesignOp::Remove(remove.clone()), window, cx)
                            })),
                    ),
            )
            .into_any_element()
    }
}

impl gpui::Focusable for GraphDesignerView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for GraphDesignerView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let script = self.script();
        let issues = self.design.issues();
        let script_ok = script.is_ok();
        let preview = match &script {
            Ok(sql) => div()
                .font_family(Theme::editor_font_family())
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text())
                .whitespace_normal()
                .children(sql.lines().map(|l| div().child(l.to_string())))
                .into_any_element(),
            Err(message) => div()
                .text_color(Theme::text_dim())
                .child(message.clone())
                .into_any_element(),
        };
        let issues_el = (!issues.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .text_color(Theme::warning())
                .children(issues.iter().map(|i| div().child(issue_text(i))))
        });
        let catalog_error = self.catalog_error.clone().map(|e| {
            div()
                .text_color(Theme::error())
                .child(catalog_failed_text(&e))
        });
        let side = div()
            .id("graph-designer-side")
            .w(px(s(320.0)))
            .flex_shrink_0()
            .h_full()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(2.0)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(graph_name_label()),
                    )
                    .child(Input::new(&self.name_input).small()),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        "graph.designer.target",
                        &[("target", &self.target_text())],
                    )),
            )
            .child(self.render_add_menu(cx))
            .children(catalog_error)
            .child(self.render_elements(cx))
            .child(div().h(px(1.0)).bg(Theme::border()))
            .child(self.render_inspector(cx))
            .children(issues_el);
        let body = div()
            .id("graph-designer-body")
            .track_focus(&self.focus_handle)
            .flex()
            .flex_row()
            .gap(px(s(12.0)))
            .flex_1()
            .min_h(px(0.0))
            .p(px(s(14.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .flex_1()
                    .min_w(px(0.0))
                    .child(div().flex_1().min_h(px(0.0)).child(self.diagram.clone()))
                    .child(
                        div()
                            .id("graph-designer-script")
                            .h(px(s(150.0)))
                            .flex_shrink_0()
                            .overflow_y_scroll()
                            .border_1()
                            .border_color(Theme::border())
                            .rounded(px(s(6.0)))
                            .p(px(s(8.0)))
                            .bg(Theme::panel_bg())
                            .child(preview),
                    ),
            )
            .child(side);
        Dialog::new("graph-designer", |this: &mut Self| &mut this.frame)
            .title(self.title())
            .easy_close(false)
            .bare_body()
            .on_close(|_this, _window, cx| cx.emit(GraphDialogEvent::Close))
            .child(body)
            .button(
                Button::new("graph-designer-undo")
                    .label(crate::localization::text("graph.designer.undo"))
                    .disabled(!self.design.can_undo())
                    .on_click(cx.listener(|this, _, window, cx| this.undo(window, cx))),
            )
            .button(
                Button::new("graph-designer-copy")
                    .label(copy_script_label())
                    .disabled(!script_ok)
                    .on_click(cx.listener(|this, _, _window, cx| this.copy_script(cx))),
            )
            .button(
                Button::new("graph-designer-open")
                    .primary()
                    .label(open_script_label())
                    .disabled(!script_ok)
                    .on_click(cx.listener(|this, _, _window, cx| this.open_script(cx))),
            )
            .build(self, window, cx)
    }
}

#[cfg(test)]
#[path = "designer_tests.rs"]
mod tests;
