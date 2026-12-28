//! Masked columns in the graph view. A graph query can return whole nodes,
//! and expanding a node reads rows that the grid never had, so the grid's
//! masks by result column are not enough: values are hidden by the names of
//! the property and of its table.

use std::collections::HashMap;

use serde_json::{Map, Value};
use sqlly_core::MaskingOverrides;
use sqlly_intel::graph::{GraphNode, GraphResult};
use sqlly_lang::graph::PropertyGraph;
use sqlly_services::masking::{MaskingRules, identifiers, same_name, should_mask_result};

use crate::result_set_difference::HIDDEN_VALUE;
use crate::results::ResultsView;

/// What is masked in the nodes and edges of one result.
#[derive(Clone, Default)]
pub struct GraphMasks {
    rules: MaskingRules,
    overrides: MaskingOverrides,
    /// The names in the query, `None` when it is not known.
    words: Option<Vec<String>>,
    /// Result columns that the grid masks, for whatever reason.
    masked: Vec<String>,
    /// Result columns that a rule covers but the grid shows.
    revealed: Vec<String>,
}

impl ResultsView {
    /// The masks for the graph of result `slot`, as they are now.
    pub(super) fn graph_masks(&self, slot: usize) -> GraphMasks {
        let rules = <MaskingRules as crate::preferences::MaskingRulesFile>::load();
        let overrides = self.masking_overrides();
        let sql = self.query_sql();
        let words = sql.map(identifiers);
        let table = sql.and_then(crate::column_layout::single_table_target);
        let table = table.as_ref().map(|(_, table)| table.as_str());
        let hidden = self.masked_columns(slot);
        let (mut masked, mut revealed) = (Vec::new(), Vec::new());
        let columns = self.result_set_at(slot).map(|set| set.columns.as_slice());
        for (i, column) in columns.unwrap_or_default().iter().enumerate() {
            let name = &column.name;
            if hidden.contains(&i) {
                masked.push(name.clone());
            } else if should_mask_result(&rules, &overrides, name, table, words.as_deref()) {
                revealed.push(name.clone());
            }
        }
        GraphMasks {
            rules,
            overrides,
            words,
            masked,
            revealed,
        }
    }
}

/// The graph that is being masked.
pub(super) struct GraphNames<'a> {
    /// Its definition, when the catalog has one.
    pub model: Option<&'a PropertyGraph>,
    /// Its labels are its tables (Apache AGE, FalkorDB).
    pub labels_are_tables: bool,
    /// The variables of the query's pattern: `a` of a column `a_email`.
    pub variables: &'a [String],
}

/// Where the properties of a node or an edge are stored.
struct Tables {
    names: Vec<String>,
    /// `names` has the stored table, not only a label for it.
    known: bool,
}

impl GraphMasks {
    /// Hides the values of masked columns in `graph`. The ids stay: they tell
    /// the nodes apart. `fetched` is set for rows that are not in the grid, so
    /// that nothing in them was revealed.
    pub(super) fn hide(&self, graph: &mut GraphResult, names: &GraphNames<'_>, fetched: bool) {
        let masked = property_names(&self.masked, names.variables);
        let revealed = match fetched {
            true => Vec::new(),
            false => property_names(&self.revealed, names.variables),
        };
        let mut known: HashMap<(String, String), bool> = HashMap::new();
        let mut is_masked = |tables: &Tables, name: &str| {
            let key = (tables.names.join("\n"), name.to_string());
            *known.entry(key).or_insert_with(|| {
                masked.iter().any(|own| same_name(own, name))
                    || !revealed.iter().any(|own| same_name(own, name)) && self.covers(tables, name)
            })
        };
        for node in &mut graph.nodes {
            let (tables, key) = tables_of_node(node, names);
            hide_values(&mut node.properties, &mut |name: &str| {
                is_masked(&tables, name)
            });
            // A node without a name is called by its key.
            for column in key {
                if !node.properties.keys().any(|own| same_name(own, &column))
                    && is_masked(&tables, &column)
                {
                    node.properties.insert(column, HIDDEN_VALUE.into());
                }
            }
        }
        for edge in &mut graph.edges {
            let scope = edge.id.split_once(':').map_or("", |(scope, _)| scope);
            let labels: Vec<String> = edge.label.iter().cloned().collect();
            let tables = tables_of_edge(scope, labels, names);
            hide_values(&mut edge.properties, &mut |name: &str| {
                is_masked(&tables, name)
            });
        }
    }

    fn covers(&self, tables: &Tables, name: &str) -> bool {
        let covers = |table: Option<&str>| {
            should_mask_result(
                &self.rules,
                &self.overrides,
                name,
                table,
                self.words.as_deref(),
            )
        };
        tables.names.iter().any(|table| covers(Some(table))) || !tables.known && covers(None)
    }

    /// Whether the grid masks the key of `node`: its id is then made from what
    /// the grid shows, and finds nothing.
    pub(super) fn key_is_masked(&self, node: &GraphNode, names: &GraphNames<'_>) -> bool {
        if names.labels_are_tables {
            return false; // They have ids of their own.
        }
        let masked = property_names(&self.masked, names.variables);
        let (_, key) = tables_of_node(node, names);
        key.iter()
            .any(|column| masked.iter().any(|own| same_name(own, column)))
    }
}

/// `node` without its hidden values, which are no keys to look for.
pub(super) fn without_hidden(mut node: GraphNode) -> GraphNode {
    node.properties
        .retain(|_, value| value.as_str() != Some(HIDDEN_VALUE));
    node
}

fn hide_values(properties: &mut Map<String, Value>, is_masked: &mut impl FnMut(&str) -> bool) {
    for (name, value) in properties.iter_mut() {
        if value.is_null() {
            continue;
        }
        if is_masked(name) {
            *value = HIDDEN_VALUE.into();
        } else {
            hide_inside(value, is_masked);
        }
    }
}

fn hide_inside(value: &mut Value, is_masked: &mut impl FnMut(&str) -> bool) {
    match value {
        Value::Object(inner) => hide_values(inner, is_masked),
        Value::Array(items) => {
            for item in items {
                hide_inside(item, is_masked);
            }
        }
        _ => {}
    }
}

/// The properties that `columns` can be: `a_email` and, of a variable `a`,
/// `email`.
fn property_names(columns: &[String], variables: &[String]) -> Vec<String> {
    let mut names = columns.to_vec();
    for column in columns {
        for variable in variables {
            let Some(start) = column.get(..variable.len()) else {
                continue;
            };
            if !start.eq_ignore_ascii_case(variable) {
                continue;
            }
            let rest = &column[variable.len()..];
            let property = [".", "__", "_"]
                .into_iter()
                .find_map(|separator| rest.strip_prefix(separator));
            names.extend(property.filter(|own| !own.is_empty()).map(str::to_string));
        }
    }
    names
}

fn with_schema(schema: Option<&String>, table: &str) -> impl Iterator<Item = String> {
    let full = schema.map(|schema| format!("{schema}.{table}"));
    std::iter::once(table.to_string()).chain(full)
}

/// The tables of `node`, and its key columns as far as they are known.
fn tables_of_node(node: &GraphNode, names: &GraphNames<'_>) -> (Tables, Vec<String>) {
    let scope = node.id.split_once(':').map_or("", |(scope, _)| scope);
    let mut tables = node.labels.clone();
    let mut key = Vec::new();
    let vertices = names.model.map_or(Vec::new(), |graph| {
        let short = scope.rsplit('.').next().unwrap_or(scope);
        match graph.vertex(scope).or_else(|| graph.vertex(short)) {
            Some(vertex) => vec![vertex],
            None => {
                let labels = node.labels.iter();
                labels
                    .flat_map(|label| graph.vertex_tables_with_label(label))
                    .collect()
            }
        }
    });
    for vertex in &vertices {
        tables.push(vertex.alias.clone());
        tables.extend(with_schema(
            vertex.table.schema.as_ref(),
            &vertex.table.name,
        ));
        key.extend(vertex.key.iter().cloned());
    }
    if scope == "node" {
        // An element written as JSON.
        key.push("id".to_string());
    }
    let known = !vertices.is_empty() || names.labels_are_tables && !node.labels.is_empty();
    let tables = Tables {
        names: tables,
        known,
    };
    (tables, key)
}

fn tables_of_edge(scope: &str, labels: Vec<String>, names: &GraphNames<'_>) -> Tables {
    let edges = names.model.map_or(Vec::new(), |graph| {
        let short = scope.rsplit('.').next().unwrap_or(scope);
        match graph.edge(scope).or_else(|| graph.edge(short)) {
            Some(edge) => vec![edge],
            None => {
                let labels = labels.iter();
                labels
                    .flat_map(|label| graph.edge_tables_with_label(label))
                    .collect()
            }
        }
    });
    let known = !edges.is_empty() || names.labels_are_tables && !labels.is_empty();
    let mut tables = labels;
    for edge in &edges {
        tables.push(edge.alias.clone());
        tables.extend(with_schema(edge.table.schema.as_ref(), &edge.table.name));
    }
    Tables {
        names: tables,
        known,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masked_graph_columns_name_their_property() {
        let columns = ["a_email".to_string(), "total".to_string()];
        let names = property_names(&columns, &["a".to_string(), "b".to_string()]);
        assert_eq!(names, ["a_email", "total", "email"]);
    }

    #[test]
    fn masked_graph_nodes_are_not_looked_up_by_a_hidden_value() {
        let mut properties = Map::new();
        properties.insert("email".into(), HIDDEN_VALUE.into());
        properties.insert("name".into(), "Ann".into());
        let node = without_hidden(GraphNode {
            id: "person:ann@x.example".into(),
            labels: vec!["Person".into()],
            properties,
            rows: vec![0],
        });
        assert_eq!(node.properties.keys().collect::<Vec<_>>(), ["name"]);
        assert_eq!(node.id, "person:ann@x.example");
    }
}
