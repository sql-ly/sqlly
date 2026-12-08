//! The SQL/PGQ adapter: `GRAPH_TABLE (g MATCH … COLUMNS …)` on PostgreSQL
//! 19, Oracle 23ai and DuckPGQ.
//!
//! Real differences (see `docs/graph/studio-dialect-notes.md`):
//! - PostgreSQL 19beta3 rejects path quantifiers, `ANY SHORTEST` and more
//!   than one path pattern per `GRAPH_TABLE`.
//! - Oracle accepts quantified groups `(-[e]->(x)){1,n}` with `LISTAGG`
//!   over the group variables, but walks may revisit nodes and it has no
//!   `ANY SHORTEST`.
//! - DuckPGQ wants a label on every element in every path pattern.
//!
//! So: a pattern that is a chain is one path pattern; any other shape is
//! one `GRAPH_TABLE` per hop joined on node keys. Paths use Oracle's
//! quantifier for shortest paths where allowed, else the generic recursive
//! walk over one-hop `GRAPH_TABLE`s.

use super::flavor::{Ctx, Flavor};
use super::plan::{
    self, CountSpec, Ident, PredicateSyntax, check_identity, edge_token_prefix, key_tag,
    literal_token, node_ident, node_token_prefix, property, render_predicate, shown_properties,
    sql_token,
};
use super::sql::{Select, like_sql, partitioned, path_mapping, recursive_walk};
use super::{CompileError, CompiledQuery, EdgeColumns, NodeColumns, ParamStyle, RowMapping};
use crate::graph::studio::identity::{KeyValue, NodeIdentity};
use crate::graph::studio::ir::{
    Direction, ExpandSpec, FetchSpec, MAX_PATH_HOPS, PathSpec, PatternSpec, Projection, SearchSpec,
};
use crate::graph::studio::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, StudioSchema, TypeId,
};
use serde_json::Value;
use sqlly_lang::graph::{GraphDialect, TableRef};

pub struct PgqGen<'a> {
    pub schema: &'a StudioSchema,
    pub f: Flavor,
    pub dialect: GraphDialect,
}

/// A vertex type bound to an element variable.
#[derive(Clone)]
struct V<'a> {
    var: String,
    def: &'a NodeTypeDef,
    label: &'a str,
    graph: &'a TableRef,
    key: Vec<String>,
}

impl<'a> V<'a> {
    fn new(var: impl Into<String>, def: &'a NodeTypeDef) -> Result<Self, CompileError> {
        let NodeSource::PgqVertex { graph, label, .. } = &def.source else {
            return Err(CompileError::Invalid(format!(
                "`{}` is not a SQL/PGQ vertex type",
                def.id
            )));
        };
        let Ident::Columns(key) = node_ident(def)? else {
            return Err(CompileError::NoStableKey(def.id.0.clone()));
        };
        Ok(Self {
            var: var.into(),
            def,
            label,
            graph,
            key,
        })
    }

    fn element(&self, f: Flavor) -> String {
        format!("({} IS {})", self.var, f.quote_ident(self.label))
    }

    fn prop(&self, f: Flavor, name: &str) -> Result<(String, Option<String>), CompileError> {
        let p = property(&self.def.id, &self.def.properties, name)?;
        Ok((
            format!("{}.{}", self.var, f.quote_ident(&p.name)),
            p.data_type.clone(),
        ))
    }

    fn key_exprs(&self, f: Flavor) -> Result<Vec<String>, CompileError> {
        self.key.iter().map(|k| Ok(self.prop(f, k)?.0)).collect()
    }

    fn key_type(&self, i: usize) -> Option<String> {
        self.key
            .get(i)
            .and_then(|k| self.def.property(k))
            .and_then(|p| p.data_type.clone())
    }

    fn key_conds(
        &self,
        f: Flavor,
        ctx: &mut Ctx,
        key: &[KeyValue],
    ) -> Result<String, CompileError> {
        let mut out = Vec::new();
        for (i, (e, k)) in self.key_exprs(f)?.iter().zip(key).enumerate() {
            out.push(format!(
                "{e} = {}",
                ctx.key_lit(f, k, self.key_type(i).as_deref())?
            ));
        }
        Ok(out.join(" AND "))
    }

    fn keys_cond(
        &self,
        f: Flavor,
        ctx: &mut Ctx,
        keys: &[&[KeyValue]],
    ) -> Result<String, CompileError> {
        if keys.len() == 1 {
            return self.key_conds(f, ctx, keys[0]);
        }
        let mut groups = Vec::new();
        for k in keys {
            groups.push(format!("({})", self.key_conds(f, ctx, k)?));
        }
        Ok(format!("({})", groups.join(" OR ")))
    }
}

struct E<'a> {
    var: String,
    def: &'a EdgeTypeDef,
    label: &'a str,
}

impl<'a> E<'a> {
    fn new(var: impl Into<String>, def: &'a EdgeTypeDef) -> Result<Self, CompileError> {
        let EdgeTypeKind::PgqEdge { label, .. } = &def.kind else {
            return Err(CompileError::Invalid(format!(
                "`{}` is not a SQL/PGQ edge type",
                def.id
            )));
        };
        Ok(Self {
            var: var.into(),
            def,
            label,
        })
    }

    fn prop(&self, f: Flavor, name: &str) -> Result<(String, Option<String>), CompileError> {
        let p = property(&self.def.id, &self.def.properties, name)?;
        Ok((
            format!("{}.{}", self.var, f.quote_ident(&p.name)),
            p.data_type.clone(),
        ))
    }

    fn key_exprs(&self, f: Flavor) -> Result<Vec<(String, char)>, CompileError> {
        self.def
            .key
            .iter()
            .map(|k| {
                Ok((
                    self.prop(f, k)?.0,
                    key_tag(self.def.properties.iter().find(|p| &p.name == k)),
                ))
            })
            .collect()
    }

    /// `-[e IS L]->` in stored direction from the left element (`forward`)
    /// or `<-[e IS L]-`.
    fn arrow(&self, f: Flavor, forward: bool) -> String {
        let inner = format!("[{} IS {}]", self.var, f.quote_ident(self.label));
        if forward {
            format!("-{inner}->")
        } else {
            format!("<-{inner}-")
        }
    }
}

struct Syntax<'s, 'a> {
    f: Flavor,
    nodes: &'s [(String, V<'a>)],
    edges: &'s [(String, E<'a>)],
}

impl PredicateSyntax for Syntax<'_, '_> {
    fn property(&self, alias: &str, prop: &str) -> Result<(String, Option<String>), CompileError> {
        if let Some((_, v)) = self.nodes.iter().find(|(a, _)| a == alias) {
            return v.prop(self.f, prop);
        }
        if let Some((_, e)) = self.edges.iter().find(|(a, _)| a == alias) {
            return e.prop(self.f, prop);
        }
        Err(CompileError::Invalid(format!(
            "the filter names `{alias}`, which is not in the query"
        )))
    }

    fn literal(
        &self,
        ctx: &mut Ctx,
        value: &Value,
        sql_type: Option<&str>,
    ) -> Result<String, CompileError> {
        ctx.lit(self.f, value, sql_type)
    }

    fn like(
        &self,
        ctx: &mut Ctx,
        expr: &str,
        text: &str,
        contains: bool,
    ) -> Result<String, CompileError> {
        like_sql(self.f, ctx, expr, text, contains)
    }
}

/// COLUMNS list + mapping, built together.
#[derive(Default)]
struct Cols {
    cols: Vec<String>,
    mapping: RowMapping,
}

impl Cols {
    fn node(
        &mut self,
        f: Flavor,
        v: &V<'_>,
        user: &str,
        props: &[&PropertyInfo],
    ) -> Result<(), CompileError> {
        let mut key_columns = Vec::new();
        for (i, e) in v.key_exprs(f)?.into_iter().enumerate() {
            let c = format!("{}_k{i}", v.var);
            self.cols.push(format!("{e} AS {c}"));
            key_columns.push(c);
        }
        let mut properties = Vec::new();
        let mut caption_column = None;
        for (i, p) in props.iter().enumerate() {
            let c = format!("{}_p{i}", v.var);
            self.cols.push(format!("{} AS {c}", v.prop(f, &p.name)?.0));
            if v.def.caption.as_deref() == Some(p.name.as_str()) {
                caption_column = Some(c.clone());
            }
            properties.push((p.name.clone(), c));
        }
        self.mapping.nodes.push(NodeColumns {
            alias: user.into(),
            type_id: Some(v.def.id.clone()),
            type_column: None,
            key_columns,
            opaque_key: false,
            caption_column,
            properties,
        });
        Ok(())
    }

    fn edge(
        &mut self,
        f: Flavor,
        e: &E<'_>,
        user: &str,
        source: &str,
        target: &str,
        props: &[&PropertyInfo],
    ) -> Result<(), CompileError> {
        let mut key_columns = Vec::new();
        for (i, (x, _)) in e.key_exprs(f)?.into_iter().enumerate() {
            let c = format!("{}_k{i}", e.var);
            self.cols.push(format!("{x} AS {c}"));
            key_columns.push(c);
        }
        let mut properties = Vec::new();
        for (i, p) in props.iter().enumerate() {
            let c = format!("{}_p{i}", e.var);
            self.cols.push(format!("{} AS {c}", e.prop(f, &p.name)?.0));
            properties.push((p.name.clone(), c));
        }
        self.mapping.edges.push(EdgeColumns {
            alias: user.into(),
            type_id: Some(e.def.id.clone()),
            type_column: None,
            source_alias: source.into(),
            target_alias: target.into(),
            key_columns,
            opaque_key: false,
            properties,
            is_virtual: false,
        });
        Ok(())
    }

    fn key_cols(&self, user: &str) -> Vec<String> {
        self.mapping
            .nodes
            .iter()
            .filter(|n| n.alias == user)
            .flat_map(|n| n.key_columns.clone())
            .collect()
    }
}

fn graph_table(
    f: Flavor,
    graph: &TableRef,
    pattern: &str,
    conds: &[String],
    cols: &[String],
) -> String {
    let mut s = format!("GRAPH_TABLE ({}\n  MATCH {pattern}", f.quote_table(graph));
    if !conds.is_empty() {
        s.push_str(&format!("\n  WHERE {}", conds.join("\n    AND ")));
    }
    s.push_str(&format!("\n  COLUMNS ({})\n)", cols.join(",\n           ")));
    s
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

impl<'a> PgqGen<'a> {
    fn same_graph(&self, a: &TableRef, b: &TableRef) -> Result<(), CompileError> {
        if a.display().eq_ignore_ascii_case(&b.display()) {
            Ok(())
        } else {
            Err(CompileError::MixedPattern(format!(
                "one GRAPH_TABLE (`{}` and `{}` are different property graphs)",
                a.display(),
                b.display()
            )))
        }
    }

    fn edge_graph(e: &EdgeTypeDef) -> Option<&TableRef> {
        match &e.kind {
            EdgeTypeKind::PgqEdge { graph, .. } => Some(graph),
            _ => None,
        }
    }

    pub fn search(&self, spec: &SearchSpec) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        let def = plan::node_type(self.schema, &spec.node_type)?;
        let v = V::new("n0", def)?;
        let mut ctx = Ctx::default();
        let mut conds = Vec::new();
        if let Some(key) = &spec.key {
            plan::check_key_arity(def, &Ident::Columns(v.key.clone()), key)?;
            conds.push(v.key_conds(f, &mut ctx, key)?);
        }
        if let Some(p) = &spec.filter {
            let nodes = [(String::new(), v.clone())];
            conds.push(render_predicate(
                p,
                &Syntax {
                    f,
                    nodes: &nodes,
                    edges: &[],
                },
                &mut ctx,
            )?);
        }
        let mut c = Cols::default();
        c.node(f, &v, "n", &shown_properties(&def.properties, false))?;
        let rows = spec.limits.rows.max(1);
        c.mapping.row_limit = Some(rows);
        let order = c.key_cols("n");
        let sql = Select {
            cols: vec!["*".into()],
            from: format!(
                "{} gt",
                graph_table(f, v.graph, &v.element(f), &conds, &c.cols)
            ),
            conds: Vec::new(),
            order,
            limit: Some((rows + 1, spec.limits.offset)),
        }
        .render(f);
        Ok(finish(sql, ctx, c.mapping, Some(rows + 1)))
    }

    pub fn fetch(
        &self,
        def: &'a NodeTypeDef,
        nodes: &[&NodeIdentity],
        spec: &FetchSpec,
    ) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        let v = V::new("n0", def)?;
        let mut ctx = Ctx::default();
        let keys: Vec<&[KeyValue]> = nodes.iter().map(|n| n.key.as_slice()).collect();
        let cond = v.keys_cond(f, &mut ctx, &keys)?;
        let mut c = Cols::default();
        c.node(f, &v, "n", &shown_properties(&def.properties, spec.wide))?;
        let order = c.key_cols("n");
        let sql = Select {
            cols: vec!["*".into()],
            from: format!(
                "{} gt",
                graph_table(f, v.graph, &v.element(f), &[cond], &c.cols)
            ),
            conds: Vec::new(),
            order,
            limit: None,
        }
        .render(f);
        Ok(finish(sql, ctx, c.mapping, None))
    }

    fn touching(
        &self,
        def: &NodeTypeDef,
        only: &[TypeId],
    ) -> Result<Vec<&'a EdgeTypeDef>, CompileError> {
        let list: Vec<&'a EdgeTypeDef> = if only.is_empty() {
            self.schema.edge_types_touching(&def.id)
        } else {
            only.iter()
                .map(|id| plan::edge_type(self.schema, id))
                .collect::<Result<_, _>>()?
        };
        Ok(list
            .into_iter()
            .filter(|e| matches!(e.kind, EdgeTypeKind::PgqEdge { .. }))
            .collect())
    }

    /// Neighbour counts. One statement per relationship and direction on
    /// DuckPGQ, whose process exits on a UNION of two GRAPH_TABLEs.
    pub fn count(&self, spec: &CountSpec<'_>) -> Result<Vec<CompiledQuery>, CompileError> {
        let f = self.f;
        let (def, _) = check_identity(self.schema, spec.node)?;
        let mut ctx = Ctx::default();
        let mut parts = Vec::new();
        for edge in self.touching(def, &[])? {
            for &out in plan::directions(spec.direction) {
                for nbr in plan::neighbour_types(edge, &def.id, out).unwrap_or_default() {
                    let nd = plan::node_type(self.schema, &nbr)?;
                    let v0 = V::new("n0", def)?;
                    let v1 = V::new("n1", nd)?;
                    let e = E::new("e0", edge)?;
                    let first_param = ctx.params.len();
                    let mut conds = vec![v0.key_conds(f, &mut ctx, &spec.node.key)?];
                    if spec.direction == Direction::Both && !out && nd.id == def.id {
                        let same: Vec<String> = v0
                            .key_exprs(f)?
                            .iter()
                            .zip(v1.key_exprs(f)?)
                            .map(|(a, b)| format!("{a} = {b}"))
                            .collect();
                        conds.push(format!("NOT ({})", same.join(" AND ")));
                    }
                    let pattern = format!("{}{}{}", v0.element(f), e.arrow(f, out), v1.element(f));
                    let cols = vec![format!("{} AS n1_k0", v1.key_exprs(f)?.remove(0))];
                    parts.push((
                        format!(
                            "SELECT {} AS edge_type, COUNT(*) AS cnt\nFROM {} gt",
                            f.string_literal(&edge.id.0),
                            graph_table(f, v0.graph, &pattern, &conds, &cols)
                        ),
                        first_param..ctx.params.len(),
                    ));
                }
            }
        }
        let mapping = RowMapping {
            count_columns: Some(("edge_type".into(), "cnt".into())),
            ..RowMapping::default()
        };
        if parts.is_empty() {
            return Ok(Vec::new());
        }
        if self.dialect == GraphDialect::DuckPgq {
            return Ok(parts
                .into_iter()
                .map(|(sql, range)| {
                    let own = Ctx {
                        params: ctx.params[range].to_vec(),
                        ..Ctx::default()
                    };
                    finish(sql, own, mapping.clone(), None)
                })
                .collect());
        }
        let sql: Vec<String> = parts.into_iter().map(|(s, _)| s).collect();
        Ok(vec![finish(sql.join("\nUNION ALL\n"), ctx, mapping, None)])
    }

    pub fn expand(
        &self,
        def: &'a NodeTypeDef,
        roots: &[&NodeIdentity],
        spec: &ExpandSpec,
    ) -> Result<Vec<CompiledQuery>, CompileError> {
        let f = self.f;
        let mut out = Vec::new();
        for edge in self.touching(def, &spec.edge_types)? {
            for &outgoing in plan::directions(spec.direction) {
                for nbr in plan::neighbour_types(edge, &def.id, outgoing).unwrap_or_default() {
                    if !spec.target_types.is_empty() && !spec.target_types.contains(&nbr) {
                        continue;
                    }
                    let nd = plan::node_type(self.schema, &nbr)?;
                    let v0 = V::new("n0", def)?;
                    let v1 = V::new("n1", nd)?;
                    let e = E::new("e0", edge)?;
                    if let Some(g) = Self::edge_graph(edge) {
                        self.same_graph(v0.graph, g)?;
                    }
                    let mut ctx = Ctx::default();
                    let keys: Vec<&[KeyValue]> = roots.iter().map(|r| r.key.as_slice()).collect();
                    let mut conds = vec![v0.keys_cond(f, &mut ctx, &keys)?];
                    if let Some(p) = &spec.filter {
                        let nodes = [(String::new(), v1.clone())];
                        conds.push(render_predicate(
                            p,
                            &Syntax {
                                f,
                                nodes: &nodes,
                                edges: &[],
                            },
                            &mut ctx,
                        )?);
                    }
                    let mut c = Cols::default();
                    c.node(f, &v0, "n", &[])?;
                    c.node(f, &v1, "nbr", &shown_properties(&nd.properties, false))?;
                    let (s, t) = if outgoing { ("n", "nbr") } else { ("nbr", "n") };
                    c.edge(f, &e, "e", s, t, &shown_properties(&edge.properties, false))?;
                    if edge.key.is_empty() {
                        ctx.note(format!(
                            "`{}` has no edge key, so parallel edges between the same two nodes show as one.",
                            edge.name
                        ));
                    }
                    let rows = spec.limits.rows.max(1);
                    let offset = spec.limits.offset;
                    c.mapping.row_limit = Some(rows);
                    c.mapping.limit_partition = Some("n".into());
                    ctx.note(format!(
                        "At most {rows} neighbours per node through `{}`; one more is requested to detect truncation.",
                        edge.name
                    ));
                    let mut order = c.key_cols("nbr");
                    order.extend(c.mapping.edges[0].key_columns.clone());
                    let pattern =
                        format!("{}{}{}", v0.element(f), e.arrow(f, outgoing), v1.element(f));
                    let gt = graph_table(f, v0.graph, &pattern, &conds, &c.cols);
                    let select = Select {
                        cols: vec!["gt.*".into()],
                        from: format!("{gt} gt"),
                        conds: Vec::new(),
                        order: order.clone(),
                        limit: Some((rows + 1, offset)),
                    };
                    let sql = if roots.len() > 1 {
                        let mut outer = c.key_cols("n");
                        outer.extend(order.clone());
                        partitioned(
                            f,
                            &select,
                            &c.key_cols("n"),
                            &order,
                            &outer,
                            rows + 1,
                            offset,
                        )
                    } else {
                        select.render(f)
                    };
                    out.push(finish(sql, ctx, c.mapping, Some(rows + 1)));
                }
            }
        }
        Ok(out)
    }

    pub fn pattern(&self, spec: &PatternSpec) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        let mut ctx = Ctx::default();
        let mut nodes: Vec<(String, V<'a>)> = Vec::new();
        for (i, pn) in spec.nodes.iter().enumerate() {
            let def = plan::node_type(self.schema, &pn.node_type)?;
            nodes.push((pn.alias.clone(), V::new(format!("n{i}"), def)?));
        }
        let graph = nodes
            .first()
            .map(|(_, v)| v.graph)
            .ok_or_else(|| CompileError::Invalid("an empty pattern".into()))?;
        for (_, v) in &nodes {
            self.same_graph(graph, v.graph)?;
        }
        let mut edges: Vec<(String, E<'a>)> = Vec::new();
        for (i, pe) in spec.edges.iter().enumerate() {
            let def = plan::edge_type(self.schema, &pe.edge_type)?;
            if let Some(g) = Self::edge_graph(def) {
                self.same_graph(graph, g)?;
            }
            edges.push((pe.alias.clone(), E::new(format!("e{i}"), def)?));
        }
        let var_of = |alias: &str| {
            nodes
                .iter()
                .position(|(a, _)| a == alias)
                .expect("validated")
        };
        let mut pinned = Vec::new();
        for pn in &spec.nodes {
            if let Some(id) = &pn.identity {
                pinned.push((var_of(&pn.alias), id.key.clone()));
            }
        }
        let chain = chain_order(spec);
        let mut c = Cols::default();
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
        let node_props = |v: &V<'a>, ua: &str| -> Result<Vec<&'a PropertyInfo>, CompileError> {
            Ok(match &spec.projection {
                Projection::Elements => shown_properties(&v.def.properties, false),
                Projection::Properties(_) => chosen(ua)
                    .iter()
                    .map(|p| property(&v.def.id, &v.def.properties, p))
                    .collect::<Result<_, _>>()?,
            })
        };
        let edge_props = |e: &E<'a>, ua: &str| -> Result<Vec<&'a PropertyInfo>, CompileError> {
            Ok(match &spec.projection {
                Projection::Elements => shown_properties(&e.def.properties, false),
                Projection::Properties(_) => chosen(ua)
                    .iter()
                    .map(|p| property(&e.def.id, &e.def.properties, p))
                    .collect::<Result<_, _>>()?,
            })
        };
        for (ua, v) in &nodes {
            c.node(f, v, ua, &node_props(v, ua)?)?;
        }
        for ((ua, e), pe) in edges.iter().zip(&spec.edges) {
            let (s, t) = plan::stored_ends(pe)?;
            c.edge(f, e, ua, s, t, &edge_props(e, ua)?)?;
        }
        let rows = spec.limits.rows.max(1);
        c.mapping.row_limit = Some(rows);
        let mut order: Vec<String> = Vec::new();
        for (ua, _) in &nodes {
            order.extend(c.key_cols(ua));
        }
        for m in &c.mapping.edges {
            order.extend(m.key_columns.clone());
        }

        let sql = if let Some(seq) = chain {
            // One path pattern: (n0 IS A)-[e0 IS K]->(n1 IS B)…
            let mut pattern = nodes[seq.nodes[0]].1.element(f);
            for (step, &ei) in seq.edges.iter().enumerate() {
                let pe = &spec.edges[ei];
                let next = seq.nodes[step + 1];
                let forward = pe.direction == Direction::Outgoing
                    && var_of(&pe.from) == seq.nodes[step]
                    || pe.direction == Direction::Incoming && var_of(&pe.to) == seq.nodes[step];
                pattern.push_str(&edges[ei].1.arrow(f, forward));
                pattern.push_str(&nodes[next].1.element(f));
            }
            let mut conds = Vec::new();
            for (i, key) in &pinned {
                conds.push(nodes[*i].1.key_conds(f, &mut ctx, key)?);
            }
            if let Some(p) = &spec.filter {
                conds.push(render_predicate(
                    p,
                    &Syntax {
                        f,
                        nodes: &nodes,
                        edges: &edges,
                    },
                    &mut ctx,
                )?);
            }
            Select {
                cols: vec!["*".into()],
                from: format!("{} gt", graph_table(f, graph, &pattern, &conds, &c.cols)),
                conds: Vec::new(),
                order,
                limit: Some((rows + 1, spec.limits.offset)),
            }
            .render(f)
        } else {
            self.pattern_joined(spec, &nodes, &edges, &pinned, &mut ctx, &c, order, rows)?
        };
        Ok(finish(sql, ctx, c.mapping, Some(rows + 1)))
    }

    /// Non-chain patterns: one GRAPH_TABLE per hop, joined on node keys;
    /// the filter is applied outside on projected columns.
    #[allow(clippy::too_many_arguments)]
    fn pattern_joined(
        &self,
        spec: &PatternSpec,
        nodes: &[(String, V<'a>)],
        edges: &[(String, E<'a>)],
        pinned: &[(usize, Vec<KeyValue>)],
        ctx: &mut Ctx,
        c: &Cols,
        order: Vec<String>,
        rows: u32,
    ) -> Result<String, CompileError> {
        let f = self.f;
        let var_of = |alias: &str| {
            nodes
                .iter()
                .position(|(a, _)| a == alias)
                .expect("validated")
        };
        // Which hop subquery carries each node's columns first.
        let mut home: Vec<Option<usize>> = vec![None; nodes.len()];
        let mut items = Vec::new();
        let mut conds = Vec::new();
        let mut col_home: Vec<(String, String)> = Vec::new();
        for (hi, ((_, e), pe)) in edges.iter().zip(&spec.edges).enumerate() {
            let (s, t) = plan::stored_ends(pe)?;
            let (si, ti) = (var_of(s), var_of(t));
            let sv = &nodes[si].1;
            let tv = &nodes[ti].1;
            let pattern = format!("{}{}{}", sv.element(f), e.arrow(f, true), tv.element(f));
            // Every column of the two nodes and the edge, so the outer
            // query can project, order and filter.
            let mut cols = Vec::new();
            for (vi, v) in [(si, sv), (ti, tv)] {
                for col in c.cols.iter().filter(|x| {
                    x.ends_with(&format!(" AS {}_k0", v.var))
                        || x.contains(&format!(" AS {}_", v.var))
                }) {
                    if !cols.contains(col) {
                        cols.push(col.clone());
                    }
                }
                let _ = vi;
            }
            for col in c
                .cols
                .iter()
                .filter(|x| x.contains(&format!(" AS {}_", e.var)))
            {
                cols.push(col.clone());
            }
            // Filter properties, projected under stable names.
            let gt = format!("g{hi}");
            for (vi, v) in [(si, sv), (ti, tv)] {
                match home[vi] {
                    None => home[vi] = Some(hi),
                    Some(h) => {
                        for k in 0..v.key.len() {
                            conds.push(format!("{gt}.{}_k{k} = g{h}.{}_k{k}", v.var, v.var));
                        }
                    }
                }
            }
            for col in &cols {
                let name = col.rsplit(" AS ").next().unwrap_or_default().to_string();
                if !col_home.iter().any(|(n, _)| n == &name) {
                    col_home.push((name, gt.clone()));
                }
            }
            items.push(format!(
                "{} {gt}",
                graph_table(f, sv.graph, &pattern, &[], &cols)
            ));
        }
        let select_cols: Vec<String> = c
            .cols
            .iter()
            .map(|x| {
                let name = x.rsplit(" AS ").next().unwrap_or_default();
                let g = col_home
                    .iter()
                    .find(|(n, _)| n == name)
                    .map(|(_, g)| g.as_str())
                    .unwrap_or("g0");
                format!("{g}.{name}")
            })
            .collect();
        let qualify = |col: &str| -> String {
            let g = col_home
                .iter()
                .find(|(n, _)| n == col)
                .map(|(_, g)| g.as_str())
                .unwrap_or("g0");
            format!("{g}.{col}")
        };
        for (i, key) in pinned {
            let v = &nodes[*i].1;
            for (k, kv) in key.iter().enumerate() {
                let lit = ctx.key_lit(f, kv, v.key_type(k).as_deref())?;
                conds.push(format!("{} = {lit}", qualify(&format!("{}_k{k}", v.var))));
            }
        }
        if spec.filter.is_some() {
            return Err(CompileError::Unsupported(
                "filters on a branching pattern".into(),
                "this SQL/PGQ server takes one path pattern per GRAPH_TABLE; filter a chain-shaped pattern instead".into(),
            ));
        }
        Ok(Select {
            cols: select_cols,
            from: items.join(",\n     "),
            conds,
            order: order.iter().map(|o| qualify(o)).collect(),
            limit: Some((rows + 1, spec.limits.offset)),
        }
        .render(f))
    }

    /// One-hop `GRAPH_TABLE` selects `(src, dst, et)` for the recursive walk.
    pub fn path_hops(
        &self,
        edge: &'a EdgeTypeDef,
        dirs: &[bool],
    ) -> Result<Vec<String>, CompileError> {
        let f = self.f;
        let mut out = Vec::new();
        for (s_id, t_id) in &edge.endpoints {
            let a = V::new("a", plan::node_type(self.schema, s_id)?)?;
            let b = V::new("b", plan::node_type(self.schema, t_id)?)?;
            let e = E::new("e", edge)?;
            let mut cols = Vec::new();
            let mut a_comps = Vec::new();
            let mut b_comps = Vec::new();
            let mut e_comps = Vec::new();
            for (i, x) in a.key_exprs(f)?.into_iter().enumerate() {
                cols.push(format!("{x} AS a_k{i}"));
                a_comps.push((format!("gt.a_k{i}"), key_tag(a.def.property(&a.key[i]))));
            }
            for (i, x) in b.key_exprs(f)?.into_iter().enumerate() {
                cols.push(format!("{x} AS b_k{i}"));
                b_comps.push((format!("gt.b_k{i}"), key_tag(b.def.property(&b.key[i]))));
            }
            for (i, (x, tag)) in e.key_exprs(f)?.into_iter().enumerate() {
                cols.push(format!("{x} AS e_k{i}"));
                e_comps.push((format!("gt.e_k{i}"), tag));
            }
            let pattern = format!("{}{}{}", a.element(f), e.arrow(f, true), b.element(f));
            let gt = graph_table(f, a.graph, &pattern, &[], &cols).replace('\n', "\n  ");
            let atok = sql_token(f, &node_token_prefix(&a.def.id.0), &a_comps);
            let btok = sql_token(f, &node_token_prefix(&b.def.id.0), &b_comps);
            for &forward in dirs {
                let etok = sql_token(f, &edge_token_prefix(&edge.id.0, !forward), &e_comps);
                let (src, dst) = if forward {
                    (&atok, &btok)
                } else {
                    (&btok, &atok)
                };
                out.push(format!(
                    "SELECT {} AS src, {} AS dst, {} AS et\n  FROM {gt} gt",
                    f.cast_text(src),
                    f.cast_text(dst),
                    f.cast_text(&etok)
                ));
            }
        }
        Ok(out)
    }

    /// Oracle-style quantified shortest path over one vertex type and one
    /// edge type: `(n0) (-[e]->(x)){1,n} (n1)`, ordered by hops.
    pub fn quantified_shortest(
        &self,
        spec: &PathSpec,
        edge: &'a EdgeTypeDef,
        def: &'a NodeTypeDef,
    ) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        if spec.max_hops > MAX_PATH_HOPS {
            return Err(CompileError::TooDeep(MAX_PATH_HOPS));
        }
        let mut ctx = Ctx::default();
        let n0 = V::new("n0", def)?;
        let x = V::new("x", def)?;
        let n1 = V::new("n1", def)?;
        let e = E::new("e", edge)?;
        let forward = spec.direction == Direction::Outgoing;
        let x_comps: Vec<(String, char)> = x
            .key_exprs(f)?
            .into_iter()
            .zip(x.key.iter().map(|k| key_tag(def.property(k))))
            .collect();
        let e_comps = e.key_exprs(f)?;
        let conds = vec![
            n0.key_conds(f, &mut ctx, &spec.from.key)?,
            n1.key_conds(f, &mut ctx, &spec.to.key)?,
        ];
        let count_expr = x.key_exprs(f)?.remove(0);
        let cols = vec![
            format!(
                "LISTAGG({}, ';') AS tail",
                sql_token(f, &node_token_prefix(&def.id.0), &x_comps)
            ),
            format!(
                "LISTAGG({}, ';') AS path_edges",
                sql_token(f, &edge_token_prefix(&edge.id.0, !forward), &e_comps)
            ),
            format!("COUNT({count_expr}) AS hops"),
        ];
        let pattern = format!(
            "{} ({}{}){{{},{}}} {}",
            n0.element(f),
            e.arrow(f, forward),
            x.element(f),
            spec.min_hops.max(1),
            spec.max_hops,
            n1.element(f)
        );
        let start = literal_token(&spec.from.type_id, &spec.from.key);
        ctx.record(Value::String(start.clone()), "path token");
        let sql = Select {
            cols: vec![
                format!(
                    "{} AS path_nodes",
                    f.concat(&[f.string_literal(&format!("{start};")), "gt.tail".into()])
                ),
                "gt.path_edges".into(),
                "gt.hops".into(),
            ],
            from: format!("{} gt", graph_table(f, n0.graph, &pattern, &conds, &cols)),
            conds: Vec::new(),
            order: vec!["gt.hops".into(), "gt.tail".into()],
            limit: Some((1, 0)),
        }
        .render(f);
        ctx.note("Shortest by hop count, from a bounded quantified pattern; ties go to the lowest key sequence.");
        let mut mapping = path_mapping(&[edge]);
        mapping.row_limit = Some(1);
        Ok(finish(sql, ctx, mapping, None))
    }

    pub fn walk(
        &self,
        spec: &PathSpec,
        hops: Vec<String>,
        edges: &[&EdgeTypeDef],
    ) -> Result<CompiledQuery, CompileError> {
        let mut ctx = Ctx::default();
        if self.dialect == GraphDialect::DuckPgq && hops.len() > 1 {
            return Err(CompileError::Unsupported(
                "paths over several relationship types or both directions".into(),
                "DuckPGQ exits on a UNION of GRAPH_TABLE queries; search one relationship type in one direction".into(),
            ));
        }
        if self.dialect == GraphDialect::PgPgq {
            ctx.note("PostgreSQL 19 rejects SQL/PGQ path quantifiers, so paths walk one-hop GRAPH_TABLE queries recursively.");
        }
        recursive_walk(self.f, spec, &hops, edges, ctx)
    }
}

/// A chain-shaped pattern in walk order: node indices and the edge index
/// between each consecutive pair. `None` for branches and cycles.
pub struct Chain {
    pub nodes: Vec<usize>,
    pub edges: Vec<usize>,
}

pub fn chain_order(spec: &PatternSpec) -> Option<Chain> {
    let n = spec.nodes.len();
    if n == 0 || spec.edges.len() + 1 != n {
        return None;
    }
    let idx = |a: &str| spec.nodes.iter().position(|p| p.alias == a);
    let mut degree = vec![0usize; n];
    for e in &spec.edges {
        degree[idx(&e.from)?] += 1;
        degree[idx(&e.to)?] += 1;
    }
    if degree.iter().any(|d| *d > 2) {
        return None;
    }
    let start = if n == 1 {
        0
    } else {
        degree.iter().position(|d| *d == 1)?
    };
    let mut nodes = vec![start];
    let mut edges = Vec::new();
    let mut used = vec![false; spec.edges.len()];
    while nodes.len() < n {
        let cur = *nodes.last()?;
        let (ei, next) = spec.edges.iter().enumerate().find_map(|(i, e)| {
            if used[i] {
                return None;
            }
            let (a, b) = (idx(&e.from)?, idx(&e.to)?);
            if a == cur {
                Some((i, b))
            } else if b == cur {
                Some((i, a))
            } else {
                None
            }
        })?;
        used[ei] = true;
        edges.push(ei);
        nodes.push(next);
    }
    Some(Chain { nodes, edges })
}
