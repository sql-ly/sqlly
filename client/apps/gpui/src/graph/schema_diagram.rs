//! Graph-schema diagram (feature 9): a property graph collapsed to its
//! labels. Each vertex label is a box listing its properties; each edge
//! label is a named arrow from every source label to every destination label
//! it can join (self-loops included). Edge labels with no endpoint
//! constraint (Apache AGE, FalkorDB, SQL Server edges without `CONNECTION`)
//! can join any two vertices, so they are listed under the canvas instead of
//! drawn.
//!
//! The pure fold ([`label_schema`] → [`to_er_graph`]) is unit tested; the
//! view embeds the relationship diagram's canvas
//! ([`crate::er_diagram::ErDiagramView::new_embedded`]) for drawing, zoom,
//! drag, layout and SVG/Mermaid export.

use gpui::{
    App, Entity, EventEmitter, FocusHandle, IntoElement, ParentElement, Render, Styled, Window,
    div, prelude::*, px,
};
use sqlly_lang::graph::{PropertyGraph, name_eq};

use crate::app::StatusLevel;
use crate::dialog::{Dialog, DialogFrame};
use crate::er_diagram::{
    ErColumn, ErDiagramEvent, ErDiagramView, ErEdge, ErEmbedded, ErGraph, ErNode,
};
use crate::graph::schema_tree::{GraphDialogEvent, graph_title};
use crate::theme::Theme;
use crate::tool_dialog::ToolDialogContext;

/// One vertex label: its properties (first spelling and type win) and the
/// vertex tables carrying it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelBox {
    pub name: String,
    pub properties: Vec<(String, Option<String>)>,
    pub tables: Vec<String>,
}

/// One edge label between two vertex labels (indices into `labels`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LabelArrow {
    pub label: String,
    pub from: usize,
    pub to: usize,
    pub tables: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LabelSchema {
    pub labels: Vec<LabelBox>,
    pub arrows: Vec<LabelArrow>,
    /// Edge labels that may join any two vertices.
    pub unconstrained: Vec<String>,
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    if !list.iter().any(|x| name_eq(x, item)) {
        list.push(item.to_string());
    }
}

/// Fold a graph to its labels. See the module docs.
pub fn label_schema(g: &PropertyGraph) -> LabelSchema {
    let mut out = LabelSchema::default();
    for v in &g.vertex_tables {
        for l in &v.labels {
            let i = match out.labels.iter().position(|b| name_eq(&b.name, &l.name)) {
                Some(i) => i,
                None => {
                    out.labels.push(LabelBox {
                        name: l.name.clone(),
                        properties: Vec::new(),
                        tables: Vec::new(),
                    });
                    out.labels.len() - 1
                }
            };
            let b = &mut out.labels[i];
            push_unique(&mut b.tables, &v.alias);
            for p in &l.properties {
                if !b.properties.iter().any(|(n, _)| name_eq(n, &p.name)) {
                    b.properties.push((p.name.clone(), p.data_type.clone()));
                }
            }
        }
    }
    let label_index =
        |name: &str, labels: &[LabelBox]| labels.iter().position(|b| name_eq(&b.name, name));
    for e in &g.edge_tables {
        if e.is_unconstrained() {
            for l in &e.labels {
                push_unique(&mut out.unconstrained, &l.name);
            }
            continue;
        }
        for c in &e.connections {
            let (Some(src), Some(dst)) =
                (g.vertex(&c.source.vertex), g.vertex(&c.destination.vertex))
            else {
                continue;
            };
            for sl in &src.labels {
                for dl in &dst.labels {
                    let (Some(from), Some(to)) = (
                        label_index(&sl.name, &out.labels),
                        label_index(&dl.name, &out.labels),
                    ) else {
                        continue;
                    };
                    for el in &e.labels {
                        match out
                            .arrows
                            .iter_mut()
                            .find(|a| a.from == from && a.to == to && name_eq(&a.label, &el.name))
                        {
                            Some(a) => push_unique(&mut a.tables, &e.alias),
                            None => out.arrows.push(LabelArrow {
                                label: el.name.clone(),
                                from,
                                to,
                                tables: vec![e.alias.clone()],
                            }),
                        }
                    }
                }
            }
        }
    }
    out
}

/// The label schema as the relationship canvas's graph: labels are the
/// boxes (properties as column rows), edge labels the named arrows.
pub fn to_er_graph(s: &LabelSchema) -> ErGraph {
    ErGraph {
        nodes: s
            .labels
            .iter()
            .map(|b| ErNode {
                schema: String::new(),
                table: b.name.clone(),
                columns_in_keys: Vec::new(),
                columns: b
                    .properties
                    .iter()
                    .map(|(name, ty)| ErColumn {
                        name: name.clone(),
                        data_type: ty.clone().unwrap_or_default(),
                        nullable: None,
                        in_key: false,
                    })
                    .collect(),
            })
            .collect(),
        edges: s
            .arrows
            .iter()
            .map(|a| ErEdge {
                from: a.from,
                to: a.to,
                label: a.label.clone(),
                pairs: Vec::new(),
            })
            .collect(),
        truncated: false,
        total_tables: s.labels.len(),
        total_relationships: s.arrows.len(),
    }
}

/// The dialog: the embedded canvas plus the unconstrained-edge legend.
pub struct GraphSchemaDiagramView {
    frame: DialogFrame,
    title: String,
    schema: LabelSchema,
    diagram: Entity<ErDiagramView>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<gpui::Subscription>,
}

impl EventEmitter<GraphDialogEvent> for GraphSchemaDiagramView {}

impl GraphSchemaDiagramView {
    pub fn new(
        context: ToolDialogContext,
        graph: &PropertyGraph,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let schema = label_schema(graph);
        let title = crate::localization::format(
            "graph.schema_diagram.title",
            &[("graph", &graph_title(graph))],
        );
        let embedded = ErEmbedded {
            title: title.clone(),
            legend: crate::localization::text("graph.schema_diagram.legend"),
            empty_text: crate::localization::text("graph.schema_diagram.empty"),
            objects: false,
        };
        let er = to_er_graph(&schema);
        let diagram = cx.new(|cx| ErDiagramView::new_embedded(context, embedded, er, window, cx));
        let sub = cx.subscribe(
            &diagram,
            |this: &mut Self, _, event: &ErDiagramEvent, cx| this.on_diagram_event(event, cx),
        );
        Self {
            frame: DialogFrame::new(Theme::scaled(980.0), Theme::scaled(660.0)),
            title,
            schema,
            diagram,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub],
        }
    }

    fn on_diagram_event(&mut self, event: &ErDiagramEvent, cx: &mut gpui::Context<Self>) {
        match event {
            ErDiagramEvent::RevealObject { name, .. } => {
                // A label box: say which vertex tables carry it.
                if let Some(b) = self.schema.labels.iter().find(|b| &b.name == name) {
                    cx.emit(GraphDialogEvent::Status {
                        level: StatusLevel::Info,
                        message: crate::localization::format(
                            "graph.schema_diagram.label_tables",
                            &[("label", &b.name), ("tables", &b.tables.join(", "))],
                        ),
                    });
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

impl gpui::Focusable for GraphSchemaDiagramView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for GraphSchemaDiagramView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let unconstrained = (!self.schema.unconstrained.is_empty()).then(|| {
            div()
                .text_size(px(Theme::font_size()))
                .text_color(Theme::text_dim())
                .child(crate::localization::format(
                    "graph.schema_diagram.unconstrained",
                    &[("labels", &self.schema.unconstrained.join(", "))],
                ))
        });
        Dialog::new("graph-schema-diagram", |this: &mut Self| &mut this.frame)
            .title(self.title.clone())
            .easy_close(true)
            .bare_body()
            .on_close(|_this, _window, cx| cx.emit(GraphDialogEvent::Close))
            .child(
                div()
                    .id("graph-schema-diagram-body")
                    .track_focus(&self.focus_handle)
                    .flex()
                    .flex_col()
                    .gap(px(s(8.0)))
                    .flex_1()
                    .min_h(px(0.0))
                    .p(px(s(14.0)))
                    .child(div().flex_1().min_h(px(0.0)).child(self.diagram.clone()))
                    .children(unconstrained),
            )
            .build(self, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::model::sample_social_graph;
    use sqlly_lang::graph::{EdgeTable, LabelDef, TableRef, VertexTable};

    #[test]
    fn social_graph_folds_to_labels_and_named_arrows() {
        let s = label_schema(&sample_social_graph());
        let names: Vec<&str> = s.labels.iter().map(|b| b.name.as_str()).collect();
        assert_eq!(names, vec!["Person", "Company", "Post", "Tag"]);
        assert_eq!(s.labels[0].properties.len(), 3);
        assert_eq!(s.labels[0].tables, vec!["person"]);
        let arrows: Vec<(&str, &str, &str)> = s
            .arrows
            .iter()
            .map(|a| {
                (
                    s.labels[a.from].name.as_str(),
                    a.label.as_str(),
                    s.labels[a.to].name.as_str(),
                )
            })
            .collect();
        assert_eq!(
            arrows,
            vec![
                ("Person", "Knows", "Person"),
                ("Person", "WorksAt", "Company"),
                ("Person", "Likes", "Post"),
                ("Post", "Tagged", "Tag"),
            ]
        );
        assert!(s.unconstrained.is_empty());
    }

    #[test]
    fn shared_labels_merge_and_unconstrained_edges_are_listed() {
        let mut g = sample_social_graph();
        // A second vertex table carrying Person with an extra property.
        g.vertex_tables.push(VertexTable {
            alias: "staff".into(),
            table: TableRef::new(None, "staff"),
            key: vec!["id".into()],
            labels: vec![LabelDef::new("person", &["id", "badge"])],
        });
        // A second edge table also labelled Knows between the same labels.
        let mut knows2 = g.edge("knows").unwrap().clone();
        knows2.alias = "knows_archive".into();
        g.edge_tables.push(knows2);
        g.edge_tables.push(EdgeTable {
            alias: "mentions".into(),
            labels: vec![LabelDef::new("Mentions", &[])],
            ..EdgeTable::default()
        });
        let s = label_schema(&g);
        assert_eq!(s.labels.len(), 4);
        assert_eq!(s.labels[0].tables, vec!["person", "staff"]);
        assert_eq!(
            s.labels[0]
                .properties
                .iter()
                .map(|(n, _)| n.as_str())
                .collect::<Vec<_>>(),
            vec!["id", "name", "age", "badge"]
        );
        let knows: Vec<&LabelArrow> = s.arrows.iter().filter(|a| a.label == "Knows").collect();
        assert_eq!(knows.len(), 1);
        assert_eq!(knows[0].tables, vec!["knows", "knows_archive"]);
        assert_eq!(s.unconstrained, vec!["Mentions"]);
    }

    #[test]
    fn er_graph_mirrors_the_label_schema() {
        let s = label_schema(&sample_social_graph());
        let er = to_er_graph(&s);
        assert_eq!(er.nodes.len(), 4);
        assert_eq!(er.nodes[0].qualified(), "Person");
        assert_eq!(er.nodes[0].columns[1].name, "name");
        assert_eq!(er.edges.len(), 4);
        assert_eq!((er.edges[0].from, er.edges[0].to), (0, 0));
        assert_eq!(er.edges[0].label, "Knows");
        assert_eq!(er.total_relationships, 4);
        let mermaid = crate::er_export::er_mermaid(&er);
        assert!(mermaid.contains("\"WorksAt\""), "{mermaid}");
    }

    #[test]
    fn empty_graph_is_an_empty_diagram() {
        let s = label_schema(&PropertyGraph::default());
        assert_eq!(s, LabelSchema::default());
        assert!(to_er_graph(&s).nodes.is_empty());
    }
}
