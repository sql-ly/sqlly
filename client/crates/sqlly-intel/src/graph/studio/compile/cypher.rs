//! The openCypher adapter: Apache AGE (`SELECT * FROM ag_catalog.cypher('g',
//! $$ … $$) AS (…)`) and FalkorDB (`GRAPH.RO_QUERY "g" "…"`).
//!
//! Nodes and relationships are addressed by `id(x)`, an engine id that is
//! only meaningful in its own graph ([`KeyValue::Opaque`]). Values are
//! Cypher string/number literals from [`cypher_literal`]; FalkorDB's
//! command line is then quoted once more by `graph_ro_query`. Type ids of
//! labels and relationship types are the label / type names themselves.
//!
//! AGE has no `shortestPath`, `reduce` or multi-type `[:A|B]` here, and its
//! operators need `ag_catalog` on the session's `search_path`.

use super::flavor::{Ctx, opaque_int};
use super::plan::{
    self, CountSpec, PredicateSyntax, check_identity, property, render_predicate, shown_properties,
};
use super::{CompileError, CompiledQuery, EdgeColumns, NodeColumns, ParamStyle, RowMapping};
use crate::graph::engines::falkordb::graph_ro_query;
use crate::graph::engines::pg_age::cypher_call;
use crate::graph::studio::identity::{KeyValue, NodeIdentity};
use crate::graph::studio::ir::{
    Direction, ExpandSpec, FetchSpec, MAX_PATH_HOPS, PathSpec, PatternSpec, Projection, SearchSpec,
};
use crate::graph::studio::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, StudioSchema,
};
use serde_json::Value;
use sqlly_lang::graph::GraphDialect;

/// A Cypher identifier: bare when plain, else backtick-quoted.
pub fn cypher_ident(name: &str) -> String {
    if !name.is_empty()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !name.as_bytes()[0].is_ascii_digit()
    {
        name.to_string()
    } else {
        format!("`{}`", name.replace('`', "``"))
    }
}

/// A Cypher literal. Strings escape `\`, `'` and control characters, so a
/// value can neither end the literal nor break the command line.
pub fn cypher_literal(value: &Value) -> Result<String, CompileError> {
    Ok(match value {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => cypher_string(s),
        _ => {
            return Err(CompileError::Invalid(
                "a filter value must be a single text, number or boolean".into(),
            ));
        }
    })
}

pub fn cypher_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04X}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

pub struct CypherGen<'a> {
    pub schema: &'a StudioSchema,
    pub dialect: GraphDialect,
}

struct Syn<'s, 'a> {
    nodes: &'s [(String, String, &'a NodeTypeDef)],
    edges: &'s [(String, String, &'a EdgeTypeDef)],
}

impl PredicateSyntax for Syn<'_, '_> {
    fn property(&self, alias: &str, prop: &str) -> Result<(String, Option<String>), CompileError> {
        if let Some((_, var, def)) = self.nodes.iter().find(|(a, _, _)| a == alias) {
            let p = property(&def.id, &def.properties, prop)?;
            return Ok((format!("{var}.{}", cypher_ident(&p.name)), None));
        }
        if let Some((_, var, def)) = self.edges.iter().find(|(a, _, _)| a == alias) {
            let p = property(&def.id, &def.properties, prop)?;
            return Ok((format!("{var}.{}", cypher_ident(&p.name)), None));
        }
        Err(CompileError::Invalid(format!(
            "the filter names `{alias}`, which is not in the query"
        )))
    }

    fn literal(
        &self,
        ctx: &mut Ctx,
        value: &Value,
        _: Option<&str>,
    ) -> Result<String, CompileError> {
        let lit = cypher_literal(value)?;
        ctx.record(value.clone(), "cypher");
        Ok(lit)
    }

    fn like(
        &self,
        ctx: &mut Ctx,
        expr: &str,
        text: &str,
        contains: bool,
    ) -> Result<String, CompileError> {
        let lower = text.to_lowercase();
        ctx.record(Value::String(lower.clone()), "cypher");
        let op = if contains { "CONTAINS" } else { "STARTS WITH" };
        Ok(format!("toLower({expr}) {op} {}", cypher_string(&lower)))
    }
}

/// RETURN items + mapping.
#[derive(Default)]
struct Ret {
    items: Vec<String>,
    names: Vec<String>,
    mapping: RowMapping,
}

impl Ret {
    fn push(&mut self, expr: String, name: String) -> String {
        self.items.push(format!("{expr} AS {name}"));
        self.names.push(name.clone());
        name
    }
}

fn finish(sql: String, ctx: Ctx, mapping: RowMapping, probe: Option<u32>) -> CompiledQuery {
    CompiledQuery {
        sql,
        params: ctx.params,
        param_style: ParamStyle::Inline,
        mapping,
        probe_limit: probe,
        notes: ctx.notes,
    }
}

fn label_of(def: &NodeTypeDef) -> Result<(&str, &str), CompileError> {
    match &def.source {
        NodeSource::CypherLabel { graph, label } => Ok((graph, label)),
        _ => Err(CompileError::Invalid(format!(
            "`{}` is not a Cypher label",
            def.id
        ))),
    }
}

fn rel_of(def: &EdgeTypeDef) -> Result<(&str, &str), CompileError> {
    match &def.kind {
        EdgeTypeKind::CypherRel { graph, rel_type } => Ok((graph, rel_type)),
        _ => Err(CompileError::Invalid(format!(
            "`{}` is not a Cypher relationship type",
            def.id
        ))),
    }
}

impl<'a> CypherGen<'a> {
    fn age(&self) -> bool {
        self.dialect == GraphDialect::PgAge
    }

    fn label_fn(&self, var: &str) -> String {
        if self.age() {
            format!("label({var})")
        } else {
            format!("labels({var})[0]")
        }
    }

    fn wrap(&self, graph: &str, body: &str, ret: &Ret) -> String {
        if self.age() {
            // Every column comes back as text: SQL drivers do not know the
            // agtype type, so `json_cells` decodes them instead.
            let cols: Vec<&str> = ret.names.iter().map(String::as_str).collect();
            let outer: Vec<String> = ret
                .names
                .iter()
                .map(|n| format!("q.{n}::text AS {n}"))
                .collect();
            format!(
                "SELECT {}\nFROM ({}) q",
                outer.join(", "),
                cypher_call(graph, body, &cols)
            )
        } else {
            graph_ro_query(graph, body)
        }
    }

    fn mapping_base(&self) -> RowMapping {
        RowMapping {
            json_cells: self.age(),
            ..RowMapping::default()
        }
    }

    fn id_cond(
        &self,
        ctx: &mut Ctx,
        var: &str,
        keys: &[&[KeyValue]],
    ) -> Result<String, CompileError> {
        let mut ids = Vec::new();
        for k in keys {
            let [k] = k else {
                return Err(CompileError::Invalid("a graph id is one value".into()));
            };
            let id = opaque_int(k)?;
            ctx.record(Value::from(id), "graph id");
            ids.push(id.to_string());
        }
        Ok(if ids.len() == 1 {
            format!("id({var}) = {}", ids[0])
        } else {
            format!("id({var}) IN [{}]", ids.join(", "))
        })
    }

    fn node_cols(
        &self,
        ret: &mut Ret,
        var: &str,
        def: Option<&NodeTypeDef>,
        user: &str,
        props: &[&PropertyInfo],
        wide: bool,
    ) {
        let key = ret.push(format!("id({var})"), format!("{var}_k0"));
        let mut properties = Vec::new();
        let mut caption_column = None;
        let type_column = if def.is_none() {
            Some(ret.push(self.label_fn(var), format!("{var}_t")))
        } else {
            None
        };
        if def.is_none() || wide {
            properties.push((
                "*".to_string(),
                ret.push(format!("properties({var})"), format!("{var}_props")),
            ));
        }
        for (i, p) in props.iter().enumerate() {
            let c = ret.push(
                format!("{var}.{}", cypher_ident(&p.name)),
                format!("{var}_p{i}"),
            );
            if def.and_then(|d| d.caption.as_deref()) == Some(p.name.as_str()) {
                caption_column = Some(c.clone());
            }
            properties.push((p.name.clone(), c));
        }
        if def.is_none() {
            // Caption by label for the labels that declare one.
            let arms: Vec<String> = self
                .schema
                .node_types
                .iter()
                .filter_map(|n| {
                    let (_, label) = label_of(n).ok()?;
                    let cap = n.caption.as_ref()?;
                    Some(format!(
                        "WHEN {} THEN {var}.{}",
                        cypher_string(label),
                        cypher_ident(cap)
                    ))
                })
                .collect();
            if !arms.is_empty() {
                caption_column = Some(ret.push(
                    format!("CASE {} {} END", self.label_fn(var), arms.join(" ")),
                    format!("{var}_c"),
                ));
            }
        }
        ret.mapping.nodes.push(NodeColumns {
            alias: user.into(),
            type_id: def.map(|d| d.id.clone()),
            type_column,
            key_columns: vec![key],
            opaque_key: true,
            caption_column,
            properties,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn edge_cols(
        &self,
        ret: &mut Ret,
        var: &str,
        def: Option<&EdgeTypeDef>,
        user: &str,
        source: &str,
        target: &str,
        props: &[&PropertyInfo],
    ) {
        let key = ret.push(format!("id({var})"), format!("{var}_k0"));
        let type_column = if def.is_none() {
            Some(ret.push(format!("type({var})"), format!("{var}_t")))
        } else {
            None
        };
        let mut properties = Vec::new();
        if def.is_none() {
            properties.push((
                "*".to_string(),
                ret.push(format!("properties({var})"), format!("{var}_props")),
            ));
        }
        for (i, p) in props.iter().enumerate() {
            properties.push((
                p.name.clone(),
                ret.push(
                    format!("{var}.{}", cypher_ident(&p.name)),
                    format!("{var}_p{i}"),
                ),
            ));
        }
        ret.mapping.edges.push(EdgeColumns {
            alias: user.into(),
            type_id: def.map(|d| d.id.clone()),
            type_column,
            source_alias: source.into(),
            target_alias: target.into(),
            key_columns: vec![key],
            opaque_key: true,
            properties,
            is_virtual: false,
        });
    }

    fn body(
        matches: &str,
        conds: &[String],
        ret: &Ret,
        order: &str,
        rows: Option<(u32, u32)>,
    ) -> String {
        let mut s = format!("MATCH {matches}");
        if !conds.is_empty() {
            s.push_str(&format!(" WHERE {}", conds.join(" AND ")));
        }
        s.push_str(&format!(" RETURN {}", ret.items.join(", ")));
        if !order.is_empty() {
            s.push_str(&format!(" ORDER BY {order}"));
        }
        if let Some((n, offset)) = rows {
            if offset > 0 {
                s.push_str(&format!(" SKIP {offset}"));
            }
            s.push_str(&format!(" LIMIT {n}"));
        }
        s
    }

    fn notes(&self, ctx: &mut Ctx) {
        if self.age() {
            ctx.note(
                "Apache AGE needs LOAD 'age' and ag_catalog on the search_path in this session.",
            );
        }
    }

    pub fn search(&self, spec: &SearchSpec) -> Result<CompiledQuery, CompileError> {
        let def = plan::node_type(self.schema, &spec.node_type)?;
        let (graph, label) = label_of(def)?;
        let mut ctx = Ctx::default();
        self.notes(&mut ctx);
        let mut conds = Vec::new();
        if let Some(key) = &spec.key {
            conds.push(self.id_cond(&mut ctx, "n0", &[key.as_slice()])?);
        }
        if let Some(p) = &spec.filter {
            let nodes = [(String::new(), "n0".to_string(), def)];
            conds.push(render_predicate(
                p,
                &Syn {
                    nodes: &nodes,
                    edges: &[],
                },
                &mut ctx,
            )?);
        }
        let mut ret = Ret {
            mapping: self.mapping_base(),
            ..Ret::default()
        };
        self.node_cols(
            &mut ret,
            "n0",
            Some(def),
            "n",
            &shown_properties(&def.properties, false),
            false,
        );
        let rows = spec.limits.rows.max(1);
        ret.mapping.row_limit = Some(rows);
        let body = Self::body(
            &format!("(n0:{})", cypher_ident(label)),
            &conds,
            &ret,
            "id(n0)",
            Some((rows + 1, spec.limits.offset)),
        );
        Ok(finish(
            self.wrap(graph, &body, &ret),
            ctx,
            ret.mapping,
            Some(rows + 1),
        ))
    }

    pub fn fetch(
        &self,
        def: &'a NodeTypeDef,
        nodes: &[&NodeIdentity],
        spec: &FetchSpec,
    ) -> Result<CompiledQuery, CompileError> {
        let (graph, label) = label_of(def)?;
        let mut ctx = Ctx::default();
        self.notes(&mut ctx);
        let keys: Vec<&[KeyValue]> = nodes.iter().map(|n| n.key.as_slice()).collect();
        let conds = vec![self.id_cond(&mut ctx, "n0", &keys)?];
        let mut ret = Ret {
            mapping: self.mapping_base(),
            ..Ret::default()
        };
        self.node_cols(
            &mut ret,
            "n0",
            Some(def),
            "n",
            &shown_properties(&def.properties, false),
            spec.wide,
        );
        let body = Self::body(
            &format!("(n0:{})", cypher_ident(label)),
            &conds,
            &ret,
            "id(n0)",
            None,
        );
        Ok(finish(
            self.wrap(graph, &body, &ret),
            ctx,
            ret.mapping,
            None,
        ))
    }

    pub fn count(&self, spec: &CountSpec<'_>) -> Result<CompiledQuery, CompileError> {
        let (def, _) = check_identity(self.schema, spec.node)?;
        let (graph, label) = label_of(def)?;
        let mut ctx = Ctx::default();
        self.notes(&mut ctx);
        let cond = self.id_cond(&mut ctx, "n0", &[spec.node.key.as_slice()])?;
        let arrow = match spec.direction {
            Direction::Outgoing => "-[e0]->",
            Direction::Incoming => "<-[e0]-",
            Direction::Both => "-[e0]-",
        };
        let mut ret = Ret {
            mapping: self.mapping_base(),
            ..Ret::default()
        };
        ret.push("type(e0)".into(), "edge_type".into());
        ret.push("count(e0)".into(), "cnt".into());
        ret.mapping.count_columns = Some(("edge_type".into(), "cnt".into()));
        let body = Self::body(
            &format!("(n0:{}){arrow}(n1)", cypher_ident(label)),
            &[cond],
            &ret,
            "",
            None,
        );
        Ok(finish(
            self.wrap(graph, &body, &ret),
            ctx,
            ret.mapping,
            None,
        ))
    }

    pub fn expand(
        &self,
        def: &'a NodeTypeDef,
        roots: &[&NodeIdentity],
        spec: &ExpandSpec,
    ) -> Result<Vec<CompiledQuery>, CompileError> {
        let (graph, label) = label_of(def)?;
        let mut rels: Vec<&EdgeTypeDef> = Vec::new();
        for id in &spec.edge_types {
            let e = plan::edge_type(self.schema, id)?;
            rel_of(e)?;
            rels.push(e);
        }
        let mut targets: Vec<&NodeTypeDef> = Vec::new();
        for id in &spec.target_types {
            let n = plan::node_type(self.schema, id)?;
            label_of(n)?;
            targets.push(n);
        }
        let mut out = Vec::new();
        // Per-node limits: one statement per expanded node.
        for root in roots {
            for &outgoing in plan::directions(spec.direction) {
                let mut ctx = Ctx::default();
                self.notes(&mut ctx);
                let mut conds = vec![self.id_cond(&mut ctx, "n0", &[root.key.as_slice()])?];
                let rel = match rels.as_slice() {
                    [one] => format!(":{}", cypher_ident(rel_of(one)?.1)),
                    [] => String::new(),
                    many => {
                        let names: Vec<String> = many
                            .iter()
                            .map(|e| Ok(cypher_string(rel_of(e)?.1)))
                            .collect::<Result<_, CompileError>>()?;
                        conds.push(format!("type(e0) IN [{}]", names.join(", ")));
                        String::new()
                    }
                };
                let nbr_label = match targets.as_slice() {
                    [one] => format!(":{}", cypher_ident(label_of(one)?.1)),
                    [] => String::new(),
                    many => {
                        let names: Vec<String> = many
                            .iter()
                            .map(|n| Ok(cypher_string(label_of(n)?.1)))
                            .collect::<Result<_, CompileError>>()?;
                        conds.push(format!("{} IN [{}]", self.label_fn("n1"), names.join(", ")));
                        String::new()
                    }
                };
                let nbr_def = (targets.len() == 1).then(|| targets[0]);
                if let Some(p) = &spec.filter {
                    let d = nbr_def.ok_or_else(|| {
                        CompileError::Invalid(
                            "a neighbour filter needs exactly one neighbour label".into(),
                        )
                    })?;
                    let nodes = [(String::new(), "n1".to_string(), d)];
                    conds.push(render_predicate(
                        p,
                        &Syn {
                            nodes: &nodes,
                            edges: &[],
                        },
                        &mut ctx,
                    )?);
                }
                let arrow = if outgoing {
                    format!("-[e0{rel}]->")
                } else {
                    format!("<-[e0{rel}]-")
                };
                let mut ret = Ret {
                    mapping: self.mapping_base(),
                    ..Ret::default()
                };
                self.node_cols(&mut ret, "n0", Some(def), "n", &[], false);
                let props = nbr_def
                    .map(|d| shown_properties(&d.properties, false))
                    .unwrap_or_default();
                self.node_cols(&mut ret, "n1", nbr_def, "nbr", &props, false);
                let rel_def = (rels.len() == 1).then(|| rels[0]);
                let eprops = rel_def
                    .map(|d| shown_properties(&d.properties, false))
                    .unwrap_or_default();
                let (s, t) = if outgoing { ("n", "nbr") } else { ("nbr", "n") };
                self.edge_cols(&mut ret, "e0", rel_def, "e", s, t, &eprops);
                let rows = spec.limits.rows.max(1);
                ret.mapping.row_limit = Some(rows);
                ctx.note(format!("At most {rows} neighbours per node; one more is requested to detect truncation."));
                let body = Self::body(
                    &format!("(n0:{}){arrow}(n1{nbr_label})", cypher_ident(label)),
                    &conds,
                    &ret,
                    "id(n1), id(e0)",
                    Some((rows + 1, spec.limits.offset)),
                );
                out.push(finish(
                    self.wrap(graph, &body, &ret),
                    ctx,
                    ret.mapping,
                    Some(rows + 1),
                ));
            }
        }
        Ok(out)
    }

    pub fn pattern(&self, spec: &PatternSpec) -> Result<CompiledQuery, CompileError> {
        let mut ctx = Ctx::default();
        self.notes(&mut ctx);
        let mut nodes: Vec<(String, String, &'a NodeTypeDef)> = Vec::new();
        let mut graph = None;
        for (i, pn) in spec.nodes.iter().enumerate() {
            let def = plan::node_type(self.schema, &pn.node_type)?;
            let (g, _) = label_of(def)?;
            if graph.is_some_and(|x: &str| x != g) {
                return Err(CompileError::MixedPattern(
                    "one Cypher query (two graphs)".into(),
                ));
            }
            graph = Some(g);
            nodes.push((pn.alias.clone(), format!("n{i}"), def));
        }
        let graph = graph.ok_or_else(|| CompileError::Invalid("an empty pattern".into()))?;
        let mut edges: Vec<(String, String, &'a EdgeTypeDef)> = Vec::new();
        let var = |a: &str| {
            nodes
                .iter()
                .find(|(x, _, _)| x == a)
                .map(|(_, v, d)| (v.clone(), *d))
                .expect("validated")
        };
        let mut parts = Vec::new();
        let mut touched = vec![false; nodes.len()];
        for (i, pe) in spec.edges.iter().enumerate() {
            let def = plan::edge_type(self.schema, &pe.edge_type)?;
            let (g, rel) = rel_of(def)?;
            if g != graph {
                return Err(CompileError::MixedPattern(
                    "one Cypher query (two graphs)".into(),
                ));
            }
            let (s, t) = plan::stored_ends(pe)?;
            let (sv, sd) = var(s);
            let (tv, td) = var(t);
            for a in [s, t] {
                if let Some(p) = nodes.iter().position(|(x, _, _)| x == a) {
                    touched[p] = true;
                }
            }
            parts.push(format!(
                "({sv}:{})-[e{i}:{}]->({tv}:{})",
                cypher_ident(label_of(sd)?.1),
                cypher_ident(rel),
                cypher_ident(label_of(td)?.1)
            ));
            edges.push((pe.alias.clone(), format!("e{i}"), def));
        }
        for (i, (_, v, d)) in nodes.iter().enumerate() {
            if !touched[i] {
                parts.push(format!("({v}:{})", cypher_ident(label_of(d)?.1)));
            }
        }
        let mut conds = Vec::new();
        for pn in &spec.nodes {
            if let Some(id) = &pn.identity {
                let (v, _) = var(&pn.alias);
                conds.push(self.id_cond(&mut ctx, &v, &[id.key.as_slice()])?);
            }
        }
        if let Some(p) = &spec.filter {
            conds.push(render_predicate(
                p,
                &Syn {
                    nodes: &nodes,
                    edges: &edges,
                },
                &mut ctx,
            )?);
        }
        let chosen = |alias: &str| -> Vec<String> {
            match &spec.projection {
                Projection::Elements => Vec::new(),
                Projection::Properties(list) => list
                    .iter()
                    .filter(|(a, _)| a == alias)
                    .map(|(_, p)| p.clone())
                    .collect(),
            }
        };
        let mut ret = Ret {
            mapping: self.mapping_base(),
            ..Ret::default()
        };
        for (ua, v, d) in &nodes {
            let props: Vec<&PropertyInfo> = match &spec.projection {
                Projection::Elements => shown_properties(&d.properties, false),
                Projection::Properties(_) => chosen(ua)
                    .iter()
                    .map(|p| property(&d.id, &d.properties, p))
                    .collect::<Result<_, _>>()?,
            };
            self.node_cols(&mut ret, v, Some(d), ua, &props, false);
        }
        for ((ua, v, d), pe) in edges.iter().zip(&spec.edges) {
            let (s, t) = plan::stored_ends(pe)?;
            let props: Vec<&PropertyInfo> = match &spec.projection {
                Projection::Elements => shown_properties(&d.properties, false),
                Projection::Properties(_) => chosen(ua)
                    .iter()
                    .map(|p| property(&d.id, &d.properties, p))
                    .collect::<Result<_, _>>()?,
            };
            self.edge_cols(&mut ret, v, Some(d), ua, s, t, &props);
        }
        let rows = spec.limits.rows.max(1);
        ret.mapping.row_limit = Some(rows);
        let order: Vec<String> = nodes
            .iter()
            .map(|(_, v, _)| format!("id({v})"))
            .chain(edges.iter().map(|(_, v, _)| format!("id({v})")))
            .collect();
        if spec.edges.len() > 1 {
            ctx.note(
                "Cypher never matches the same relationship twice in one pattern (SQL joins may).",
            );
        }
        let body = Self::body(
            &parts.join(", "),
            &conds,
            &ret,
            &order.join(", "),
            Some((rows + 1, spec.limits.offset)),
        );
        Ok(finish(
            self.wrap(graph, &body, &ret),
            ctx,
            ret.mapping,
            Some(rows + 1),
        ))
    }

    pub fn path(&self, spec: &PathSpec) -> Result<CompiledQuery, CompileError> {
        if spec.max_hops > MAX_PATH_HOPS {
            return Err(CompileError::TooDeep(MAX_PATH_HOPS));
        }
        let (from_def, _) = check_identity(self.schema, &spec.from)?;
        let (to_def, _) = check_identity(self.schema, &spec.to)?;
        let (graph, from_label) = label_of(from_def)?;
        let (_, to_label) = label_of(to_def)?;
        let mut ctx = Ctx::default();
        self.notes(&mut ctx);
        let mut rel_names = Vec::new();
        for id in &spec.edge_types {
            rel_names.push(cypher_ident(rel_of(plan::edge_type(self.schema, id)?)?.1));
        }
        if rel_names.len() > 1 && self.age() {
            return Err(CompileError::Unsupported(
                "paths over several relationship types".into(),
                "Apache AGE variable-length patterns take one relationship type".into(),
            ));
        }
        let types = if rel_names.is_empty() {
            String::new()
        } else {
            format!(":{}", rel_names.join("|"))
        };
        let range = format!("*{}..{}", spec.min_hops.max(1), spec.max_hops);
        let (l, r) = match spec.direction {
            Direction::Outgoing => ("-", "->"),
            Direction::Incoming => ("<-", "-"),
            Direction::Both => ("-", "-"),
        };
        let rel = format!("{l}[{types}{range}]{r}");
        let s_cond = self.id_cond(&mut ctx, "s", &[spec.from.key.as_slice()])?;
        let t_cond = self.id_cond(&mut ctx, "t", &[spec.to.key.as_slice()])?;
        let mut ret = Ret {
            mapping: self.mapping_base(),
            ..Ret::default()
        };
        let nodes = ret.push("[x IN nodes(p) | id(x)]".into(), "path_nodes".into());
        let edges = ret.push(
            "[r IN relationships(p) | id(r)]".into(),
            "path_edges".into(),
        );
        let ntypes = ret.push(
            format!("[x IN nodes(p) | {}]", self.label_fn("x")),
            "path_node_types".into(),
        );
        let etypes = ret.push(
            "[r IN relationships(p) | type(r)]".into(),
            "path_edge_types".into(),
        );
        let starts = ret.push(
            "[r IN relationships(p) | id(startNode(r))]".into(),
            "path_edge_starts".into(),
        );
        ret.push("length(p)".into(), "hops".into());
        ret.mapping.path_node_keys_column = Some(nodes);
        ret.mapping.path_edge_keys_column = Some(edges);
        ret.mapping.path_node_types_column = Some(ntypes);
        ret.mapping.path_edge_types_column = Some(etypes);
        ret.mapping.path_edge_sources_column = Some(starts);
        let rows = if spec.shortest {
            1
        } else {
            spec.limits.rows.max(1)
        };
        ret.mapping.row_limit = Some(rows);
        let anchors = format!(
            "(s:{}), (t:{})",
            cypher_ident(from_label),
            cypher_ident(to_label)
        );
        let body = if spec.shortest && !self.age() {
            // FalkorDB takes shortestPath only in WITH/RETURN.
            ctx.note("shortestPath returns one path when several are equally short.");
            format!(
                "MATCH {anchors} WHERE {s_cond} AND {t_cond} WITH shortestPath((s){rel}(t)) AS p WHERE p IS NOT NULL RETURN {} LIMIT 1",
                ret.items.join(", ")
            )
        } else {
            let simple = "size([i IN range(0, size(nodes(p)) - 2) WHERE nodes(p)[i] IN nodes(p)[i + 1..]]) = 0";
            let limit = if spec.shortest { 1 } else { rows + 1 };
            if spec.shortest {
                ctx.note("Shortest by hop count from a bounded variable-length match; ties are broken by the server.");
            }
            let skip = if spec.limits.offset > 0 && !spec.shortest {
                format!(" SKIP {}", spec.limits.offset)
            } else {
                String::new()
            };
            format!(
                "MATCH p = (s:{}){rel}(t:{}) WHERE {s_cond} AND {t_cond} AND {simple} RETURN {} ORDER BY length(p){skip} LIMIT {limit}",
                cypher_ident(from_label),
                cypher_ident(to_label),
                ret.items.join(", ")
            )
        };
        ctx.note(format!(
            "Paths up to {} hops; no node is visited twice.",
            spec.max_hops
        ));
        let probe = (!spec.shortest).then_some(rows + 1);
        Ok(finish(
            self.wrap(graph, &body, &ret),
            ctx,
            ret.mapping,
            probe,
        ))
    }
}
