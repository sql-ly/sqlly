//! Who uses whom in a Kusto database, read from the definitions themselves
//! with the KQL lexer: a table named in a comment, a string or a `project`
//! list is not a use of it.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_lang::kql::lexer::{Token, TokenKind, lex};

use crate::schema_script::{
    Definition, ObjectKey, ObjectKind, Owner, Schema, export_parts, unquote,
};

/// The entities of a database, or those one query uses.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Names {
    pub tables: BTreeSet<String>,
    pub functions: BTreeSet<String>,
    pub views: BTreeSet<String>,
    pub external_tables: BTreeSet<String>,
    /// Entities of other databases, as `database.name` or
    /// `cluster/database.name`.
    pub elsewhere: BTreeSet<String>,
}

/// Calls whose arguments can be whole tables.
const TAKES_TABLES: &[&str] = &["toscalar", "materialize", "in", "union", "join", "lookup"];

#[derive(Clone, Copy, Default)]
struct Frame {
    /// A name here would be a table.
    expect: bool,
    /// A comma starts another table.
    list: bool,
}

/// The members of `known` that `query` uses. `parameters` is the parameter
/// list of the function whose body `query` is; its names hide entities.
pub fn references(query: &str, parameters: &str, known: &Names) -> Names {
    let tokens: Vec<Token> = significant(query);
    let mut locals: BTreeSet<String> = parameter_names(parameters);
    // `let T = T | …` means the table on the right.
    let mut pending: Vec<(usize, String)> = Vec::new();
    let mut used = Names::default();
    let mut frames = vec![Frame {
        expect: true,
        list: false,
    }];
    let text = |i: usize| tokens.get(i).map_or("", |t| t.text(query));
    let kind = |i: usize| tokens.get(i).map(|t| t.kind);
    let mut i = 0;
    while i < tokens.len() {
        let depth = frames.len();
        let Some(frame) = frames.last_mut() else {
            break;
        };
        match tokens[i].kind {
            TokenKind::Semicolon => {
                pending.retain(|(at, name)| {
                    if *at >= depth {
                        locals.insert(name.clone());
                    }
                    *at < depth
                });
                *frame = Frame {
                    expect: true,
                    list: false,
                };
                i += 1;
                continue;
            }
            TokenKind::Comma => {
                frame.expect = frame.list;
                i += 1;
                continue;
            }
            TokenKind::Pipe => {
                *frame = match text(i + 1) {
                    "union" => Frame {
                        expect: true,
                        list: true,
                    },
                    "join" | "lookup" => Frame {
                        expect: true,
                        list: false,
                    },
                    _ => Frame::default(),
                };
                i += 2;
                continue;
            }
            TokenKind::LBrace => {
                frame.expect = false;
                frames.push(Frame {
                    expect: true,
                    list: false,
                });
                i += 1;
                continue;
            }
            TokenKind::LParen => {
                let before = i.checked_sub(1).map_or("", text);
                let inner = if frame.expect {
                    Frame {
                        expect: true,
                        list: false,
                    }
                } else if TAKES_TABLES.contains(&before)
                    || matches!(before, "!in" | "!in~" | "~")
                    || known.functions.contains(before)
                    || locals.contains(before)
                {
                    Frame {
                        expect: true,
                        list: true,
                    }
                } else {
                    // `(T | …` is a table wherever it stands.
                    let after = name_at(query, &tokens, i + 1).map(|(_, next)| next);
                    Frame {
                        expect: after.and_then(kind) == Some(TokenKind::Pipe),
                        list: false,
                    }
                };
                frame.expect = false;
                frames.push(inner);
                i += 1;
                continue;
            }
            TokenKind::RParen | TokenKind::RBrace | TokenKind::RBracket => {
                if frames.len() > 1 {
                    frames.pop();
                }
                i += 1;
                continue;
            }
            TokenKind::Op if frame.expect && frame.list && text(i) == "*" => {
                used.tables.extend(known.tables.iter().cloned());
                frame.expect = false;
                i += 1;
                continue;
            }
            _ => {}
        }
        let Some((name, next)) = name_at(query, &tokens, i) else {
            if tokens[i].kind == TokenKind::LBracket {
                frame.expect = false;
                frames.push(Frame::default());
            } else if !(frame.expect && tokens[i].kind == TokenKind::Op) {
                frame.expect = false;
            }
            i += 1;
            continue;
        };
        let member = i > 0 && kind(i - 1) == Some(TokenKind::Dot);
        let plain = tokens[i].kind == TokenKind::Ident;
        if plain && !member {
            match name.as_str() {
                "let" if frame.expect => {
                    if let Some((local, after)) = name_at(query, &tokens, i + 1)
                        && text(after) == "="
                    {
                        pending.push((depth, local));
                        // Still expecting: the value may be a table.
                        i = after + 1;
                        continue;
                    }
                }
                "union" if frame.expect => {
                    frame.list = true;
                    i = next;
                    continue;
                }
                "database" | "cluster" => {
                    if let Some((path, after)) = elsewhere_at(query, &tokens, i) {
                        used.elsewhere.insert(path);
                        frame.expect = false;
                        i = after;
                        continue;
                    }
                }
                "table" | "external_table" | "materialized_view"
                    if kind(next) == Some(TokenKind::LParen)
                        && kind(next + 1) == Some(TokenKind::String) =>
                {
                    if let Some(target) = unquote(text(next + 1)) {
                        match name.as_str() {
                            "external_table" => {
                                keep(&known.external_tables, &mut used.external_tables, &target)
                            }
                            "materialized_view" => keep(&known.views, &mut used.views, &target),
                            _ => {
                                keep(&known.tables, &mut used.tables, &target)
                                    || keep(&known.views, &mut used.views, &target)
                            }
                        };
                    }
                    frame.expect = false;
                    i = next;
                    continue;
                }
                _ => {}
            }
        }
        // `kind=inner`, `hint.strategy=shuffle`, `withsource=Name`: an option
        // of the operator, still ahead of its table.
        if frame.expect && plain {
            let mut end = next;
            while kind(end) == Some(TokenKind::Dot) && kind(end + 1) == Some(TokenKind::Ident) {
                end += 2;
            }
            if text(end) == "=" {
                i = name_at(query, &tokens, end + 1).map_or(end + 2, |(_, after)| after);
                continue;
            }
        }
        // A lambda's parameter: `(T:(a:int)) { … }`.
        if text(next) == ":" && depth > 1 {
            locals.insert(name);
            frame.expect = false;
            i = next;
            continue;
        }
        let called = kind(next) == Some(TokenKind::LParen);
        if !member && !locals.contains(&name) && (called || frame.expect) {
            let found = keep(&known.functions, &mut used.functions, &name);
            if !found && !called {
                let star = tokens
                    .get(next)
                    .is_some_and(|t| t.text(query) == "*" && t.start == tokens[next - 1].end);
                if star && frame.list {
                    used.tables.extend(
                        known
                            .tables
                            .iter()
                            .filter(|t| t.starts_with(&name))
                            .cloned(),
                    );
                } else if !keep(&known.tables, &mut used.tables, &name) {
                    keep(&known.views, &mut used.views, &name);
                }
            }
        }
        frame.expect = false;
        i = next;
    }
    used
}

fn keep(known: &BTreeSet<String>, used: &mut BTreeSet<String>, name: &str) -> bool {
    let found = known.contains(name);
    if found {
        used.insert(name.to_string());
    }
    found
}

fn significant(src: &str) -> Vec<Token> {
    lex(src)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect()
}

/// A plain or bracketed name at `i`, and the index after it.
fn name_at(src: &str, tokens: &[Token], i: usize) -> Option<(String, usize)> {
    let token = tokens.get(i)?;
    match token.kind {
        TokenKind::Ident => Some((token.text(src).to_string(), i + 1)),
        TokenKind::LBracket => {
            // After a value it reads a member: `Props['T']`.
            let value_before = i > 0
                && matches!(
                    tokens[i - 1].kind,
                    TokenKind::Ident | TokenKind::RBracket | TokenKind::RParen
                )
                && tokens[i - 1].end == token.start;
            let name = tokens
                .get(i + 1)
                .filter(|t| t.kind == TokenKind::String && !value_before)?;
            (tokens.get(i + 2)?.kind == TokenKind::RBracket).then_some(())?;
            Some((unquote(name.text(src))?, i + 3))
        }
        _ => None,
    }
}

/// `cluster('c').database('d').T` or `database('d').table('T')` at `i`.
fn elsewhere_at(src: &str, tokens: &[Token], mut i: usize) -> Option<(String, usize)> {
    let mut path = String::new();
    loop {
        let (name, next) = name_at(src, tokens, i)?;
        let argument = tokens
            .get(next)
            .filter(|t| t.kind == TokenKind::LParen)
            .and_then(|_| tokens.get(next + 1))
            .filter(|t| t.kind == TokenKind::String);
        let called = matches!(
            name.as_str(),
            "cluster" | "database" | "table" | "external_table" | "materialized_view"
        );
        let (part, end) = match argument {
            Some(argument) if called => {
                // `table('T', 'hotcache')` has more before the bracket.
                let mut end = next + 2;
                while tokens.get(end)?.kind != TokenKind::RParen {
                    end += 1;
                }
                (unquote(argument.text(src))?, end + 1)
            }
            _ => (name.clone(), next),
        };
        path.push_str(&part);
        let goes_on = matches!(name.as_str(), "cluster" | "database");
        if !(goes_on && argument.is_some()) {
            return Some((path, end));
        }
        (tokens.get(end)?.kind == TokenKind::Dot).then_some(())?;
        path.push(if name == "cluster" { '/' } else { '.' });
        i = end + 1;
    }
}

/// The names of `(a:string, T:(x:long))`: those right before a `:` and not
/// inside another bracket.
fn parameter_names(parameters: &str) -> BTreeSet<String> {
    let tokens = significant(parameters);
    let mut depth = 0i32;
    let mut out = BTreeSet::new();
    for (i, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth -= 1,
            _ => {}
        }
        if depth == 1
            && let Some((name, next)) = name_at(parameters, &tokens, i)
            && tokens.get(next).is_some_and(|t| t.text(parameters) == ":")
        {
            out.insert(name);
        }
    }
    out
}

// ---- the graph ---------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum NodeKind {
    Table,
    Function,
    MaterializedView,
    ExternalTable,
    ContinuousExport,
    /// In another database.
    Elsewhere,
    /// Named by a definition, but not in the schema.
    Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EdgeKind {
    /// The query of `to` reads or calls `from`.
    Uses,
    /// `from` is the source table of the view `to`.
    ViewSource,
    /// Rows that arrive in `from` are added to `to` by its update policy.
    UpdatePolicy,
    /// The same, but the policy is switched off.
    UpdatePolicyOff,
    /// `from` is an export that writes to the external table `to`.
    ExportsTo,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Node {
    pub kind: NodeKind,
    pub name: String,
}

/// Points the way data flows, from the source to what uses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    pub kind: EdgeKind,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    /// Tables whose update policy could not be read.
    pub unread_policies: Vec<String>,
}

impl Graph {
    /// Only what `name` is connected to, directly or through others.
    pub fn around(&self, kind: NodeKind, name: &str) -> Graph {
        let Some(start) = self
            .nodes
            .iter()
            .position(|n| n.kind == kind && n.name == name)
        else {
            return Graph::default();
        };
        let mut keep = BTreeSet::from([start]);
        // Upstream and downstream apart: a sibling that shares a source is
        // not something this one depends on.
        for downstream in [true, false] {
            let mut queue = vec![start];
            while let Some(at) = queue.pop() {
                for edge in &self.edges {
                    let (here, there) = if downstream {
                        (edge.from, edge.to)
                    } else {
                        (edge.to, edge.from)
                    };
                    if here == at && keep.insert(there) {
                        queue.push(there);
                    }
                }
            }
        }
        let index: BTreeMap<usize, usize> = keep
            .iter()
            .enumerate()
            .map(|(new, old)| (*old, new))
            .collect();
        Graph {
            nodes: keep.iter().map(|&i| self.nodes[i].clone()).collect(),
            edges: self
                .edges
                .iter()
                .filter_map(|e| {
                    Some(Edge {
                        from: *index.get(&e.from)?,
                        to: *index.get(&e.to)?,
                        kind: e.kind,
                    })
                })
                .collect(),
            unread_policies: self.unread_policies.clone(),
        }
    }

    /// Nodes with at least one edge.
    pub fn connected(&self) -> BTreeSet<usize> {
        self.edges.iter().flat_map(|e| [e.from, e.to]).collect()
    }
}

#[derive(Default)]
struct Builder {
    nodes: BTreeSet<Node>,
    edges: BTreeSet<(Node, Node, EdgeKind)>,
}

impl Builder {
    fn node(&mut self, kind: NodeKind, name: &str) -> Node {
        let node = Node {
            kind,
            name: name.to_string(),
        };
        self.nodes.insert(node.clone());
        node
    }

    fn edge(&mut self, from: Node, to: &Node, kind: EdgeKind) {
        self.edges.insert((from, to.clone(), kind));
    }

    fn uses(&mut self, used: &Names, to: &Node) {
        for (kind, names) in [
            (NodeKind::Table, &used.tables),
            (NodeKind::Function, &used.functions),
            (NodeKind::MaterializedView, &used.views),
            (NodeKind::ExternalTable, &used.external_tables),
            (NodeKind::Elsewhere, &used.elsewhere),
        ] {
            for name in names {
                let from = self.node(kind, name);
                // A recursive name is the entity itself, not a use.
                if from != *to {
                    self.edge(from, to, EdgeKind::Uses);
                }
            }
        }
    }
}

/// One entry of an update policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateRule {
    pub enabled: bool,
    pub source: String,
    pub query: String,
}

/// The rules in the text after `policy update`; `None` when it is not the
/// JSON list that policy is.
pub fn update_rules(tail: &str) -> Option<Vec<UpdateRule>> {
    if tail.trim() == "null" {
        return Some(Vec::new());
    }
    let mut json = String::new();
    for token in significant(tail) {
        json.push_str(&unquote(token.text(tail))?);
    }
    let value: serde_json::Value = serde_json::from_str(&json).ok()?;
    if value.is_null() {
        return Some(Vec::new());
    }
    value
        .as_array()?
        .iter()
        .map(|rule| {
            let field = |name: &str| {
                rule.as_object()?
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case(name))
                    .map(|(_, value)| value)
            };
            Some(UpdateRule {
                enabled: field("IsEnabled").and_then(serde_json::Value::as_bool) != Some(false),
                source: field("Source")?.as_str()?.to_string(),
                query: field("Query")?.as_str()?.to_string(),
            })
        })
        .collect()
}

pub fn graph(schema: &Schema) -> Graph {
    let known = schema.names();
    let mut builder = Builder::default();
    let mut unread_policies = Vec::new();
    let table_or_missing = |name: &str| {
        let kind = if known.tables.contains(name) {
            NodeKind::Table
        } else if known.views.contains(name) {
            NodeKind::MaterializedView
        } else {
            NodeKind::Missing
        };
        (kind, name.to_string())
    };
    for (key, definition) in &schema.objects {
        match definition {
            Definition::Table(_) => {
                builder.node(NodeKind::Table, &key.name);
            }
            Definition::ExternalTable { .. } => {
                builder.node(NodeKind::ExternalTable, &key.name);
            }
            Definition::Function(function) => {
                let to = builder.node(NodeKind::Function, &key.name);
                builder.uses(
                    &references(&function.body, &function.parameters, &known),
                    &to,
                );
            }
            Definition::MaterializedView(view) => {
                let to = builder.node(NodeKind::MaterializedView, &key.name);
                let (kind, name) = table_or_missing(&view.source);
                let from = builder.node(kind, &name);
                builder.edge(from, &to, EdgeKind::ViewSource);
                let mut used = references(&view.query, "", &known);
                used.tables.remove(&view.source);
                used.views.remove(&view.source);
                builder.uses(&used, &to);
            }
            Definition::ContinuousExport { tail } => {
                let export = builder.node(NodeKind::ContinuousExport, &key.name);
                if let Some((target, query)) = export_parts(tail) {
                    builder.uses(&references(query, "", &known), &export);
                    let kind = if known.external_tables.contains(&target) {
                        NodeKind::ExternalTable
                    } else {
                        NodeKind::Missing
                    };
                    let to = builder.node(kind, &target);
                    builder.edge(export, &to, EdgeKind::ExportsTo);
                }
            }
            Definition::Policy { tail, .. } if key.name == "update" => {
                let Owner::Table(target) = &key.owner else {
                    continue;
                };
                let Some(rules) = update_rules(tail) else {
                    unread_policies.push(target.clone());
                    continue;
                };
                let (kind, name) = table_or_missing(target);
                let to = builder.node(kind, &name);
                for rule in rules {
                    let (kind, name) = table_or_missing(&rule.source);
                    let from = builder.node(kind, &name);
                    let kind = if rule.enabled {
                        EdgeKind::UpdatePolicy
                    } else {
                        EdgeKind::UpdatePolicyOff
                    };
                    builder.edge(from, &to, kind);
                    let mut used = references(&rule.query, "", &known);
                    used.tables.remove(&rule.source);
                    builder.uses(&used, &to);
                }
            }
            Definition::Policy { .. } | Definition::Mapping { .. } => {}
        }
    }
    let nodes: Vec<Node> = builder.nodes.into_iter().collect();
    let at = |node: &Node| nodes.binary_search(node).ok();
    let edges = builder
        .edges
        .iter()
        .filter_map(|(from, to, kind)| {
            Some(Edge {
                from: at(from)?,
                to: at(to)?,
                kind: *kind,
            })
        })
        .collect();
    Graph {
        nodes,
        edges,
        unread_policies,
    }
}

/// The schema object behind a node, when the schema has it.
pub fn object_key(node: &Node) -> Option<ObjectKey> {
    let kind = match node.kind {
        NodeKind::Table => ObjectKind::Table,
        NodeKind::Function => ObjectKind::Function,
        NodeKind::MaterializedView => ObjectKind::MaterializedView,
        NodeKind::ExternalTable => ObjectKind::ExternalTable,
        NodeKind::ContinuousExport => ObjectKind::ContinuousExport,
        NodeKind::Elsewhere | NodeKind::Missing => return None,
    };
    Some(ObjectKey::new(kind, node.name.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|n| (*n).to_string()).collect()
    }

    fn known() -> Names {
        Names {
            tables: set(&["Raw", "Events", "EventsOld", "Level", "it's"]),
            functions: set(&["Parse", "Limit"]),
            views: set(&["Latest"]),
            external_tables: set(&["Lake"]),
            elsewhere: BTreeSet::new(),
        }
    }

    fn uses(query: &str) -> Names {
        references(query, "", &known())
    }

    #[test]
    fn finds_tables_where_a_query_can_name_one() {
        assert_eq!(uses("Raw | where a == 1").tables, set(&["Raw"]));
        assert_eq!(uses("{ ['it\\'s'] | take 1 }").tables, set(&["it's"]));
        assert_eq!(
            uses("Raw | join kind=inner hint.strategy=broadcast (Events | take 1) on Id").tables,
            set(&["Raw", "Events"])
        );
        assert_eq!(
            uses("Raw | lookup Level on Id").tables,
            set(&["Raw", "Level"])
        );
        assert_eq!(
            uses("union withsource=Src kind=outer Raw, (Events | take 5), Latest").tables,
            set(&["Raw", "Events"])
        );
        assert_eq!(uses("union Events*").tables, set(&["Events", "EventsOld"]));
        assert_eq!(
            uses("print x = toscalar(Raw | count)").tables,
            set(&["Raw"])
        );
        assert_eq!(
            uses("Raw | where Id !in (Events)").tables,
            set(&["Raw", "Events"])
        );
        assert_eq!(uses("Raw | invoke Parse()").functions, set(&["Parse"]));
        assert_eq!(uses("Raw | take Limit()").functions, set(&["Limit"]));
        assert_eq!(
            uses("external_table('Lake') | take 1").external_tables,
            set(&["Lake"])
        );
        assert_eq!(uses("materialized_view('Latest')").views, set(&["Latest"]));
    }

    #[test]
    fn a_column_comment_or_string_of_the_same_name_is_not_a_use() {
        let found = uses(
            "Raw // Events\n| extend a = 'Events', b = Props.Events, c = Props['Events']\n| summarize count() by Level, x = max(Level)\n| project Level, Events",
        );
        assert_eq!(found.tables, set(&["Raw"]));
        assert_eq!(found.functions, set(&[]));
    }

    #[test]
    fn local_names_hide_entities_after_they_are_set() {
        assert_eq!(
            uses("let Raw = Events | take 1; Raw | count").tables,
            set(&["Events"])
        );
        assert_eq!(
            uses("let Raw = Raw | take 1; Raw | count").tables,
            set(&["Raw"])
        );
        assert_eq!(
            uses("let f = (Events:(a:int)) { Events | count }; f(Raw)").tables,
            set(&["Raw"])
        );
        assert_eq!(
            references("{ Raw | count }", "(Raw:(a:int), n:long)", &known()).tables,
            set(&[])
        );
    }

    #[test]
    fn another_database_is_not_this_one() {
        let found =
            uses("database('Other').Raw | union cluster('c').database('d').table('Events')");
        assert_eq!(found.tables, set(&[]));
        assert_eq!(found.elsewhere, set(&["Other.Raw", "c/d.Events"]));
    }

    #[test]
    fn update_policies_views_and_exports_become_edges() {
        let mut schema = Schema::default();
        schema.read_script(
            r#"
.create table Raw (a:string)
.create table Clean (a:string)
.create table Odd (a:string)
.create function Parse() { Raw | where a != '' }
.create materialized-view V on table Clean { Clean | summarize count() by a }
.create external table Lake (a:string) kind=storage dataformat=csv ('x')
.create continuous-export E over (Clean) to table Lake with (intervalBetweenRuns=1h) <| Clean
.alter table Clean policy update @'[{"IsEnabled":true,"Source":"Raw","Query":"Parse()"},{"IsEnabled":false,"Source":"Gone","Query":"Gone"}]'
.alter table Odd policy update 'nonsense'
"#,
        );
        assert!(schema.is_complete(), "{:?}", schema.unread);
        let graph = graph(&schema);
        let named: BTreeSet<(String, String, EdgeKind)> = graph
            .edges
            .iter()
            .map(|e| {
                (
                    graph.nodes[e.from].name.clone(),
                    graph.nodes[e.to].name.clone(),
                    e.kind,
                )
            })
            .collect();
        let edge = |a: &str, b: &str, k| (a.to_string(), b.to_string(), k);
        assert_eq!(
            named,
            BTreeSet::from([
                edge("Raw", "Parse", EdgeKind::Uses),
                edge("Parse", "Clean", EdgeKind::Uses),
                edge("Raw", "Clean", EdgeKind::UpdatePolicy),
                edge("Gone", "Clean", EdgeKind::UpdatePolicyOff),
                edge("Clean", "V", EdgeKind::ViewSource),
                edge("Clean", "E", EdgeKind::Uses),
                edge("E", "Lake", EdgeKind::ExportsTo),
            ])
        );
        assert_eq!(graph.unread_policies, vec!["Odd"]);
        assert!(
            graph
                .nodes
                .iter()
                .any(|n| n.kind == NodeKind::Missing && n.name == "Gone")
        );
        let around = graph.around(NodeKind::MaterializedView, "V");
        assert!(around.nodes.iter().any(|n| n.name == "Raw"));
        assert!(!around.nodes.iter().any(|n| n.name == "Lake"));
    }
}
