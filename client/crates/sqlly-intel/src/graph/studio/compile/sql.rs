//! The SQL adapter: relational tables (FK joins, junctions, configured
//! joins) on every SQL engine, and SQL Server node/edge tables (`MATCH`,
//! `SHORTEST_PATH`). Both kinds live in one `FROM`, so a SQL Server
//! pattern can mix native and relational hops in one statement (§5.4).
//!
//! Statements are comma joins with conditions in `WHERE` (what `MATCH`
//! needs), except where a missing endpoint must be reported (G35): then
//! the neighbour is `LEFT JOIN`ed and [`super::rows`] lists rows whose
//! endpoint did not resolve instead of drawing them.

use super::flavor::{Ctx, Flavor};
use super::plan::{
    self, CountSpec, Ident, PredicateSyntax, check_identity, edge_ident, edge_is_virtual,
    edge_token_prefix, key_tag, literal_token, node_ident, node_token_prefix, property,
    render_predicate, shown_properties, sql_token,
};
use super::{CompileError, CompiledQuery, EdgeColumns, NodeColumns, ParamStyle, RowMapping};
use crate::graph::studio::identity::{KeyValue, NodeIdentity};
use crate::graph::studio::ir::{
    ExpandSpec, FetchSpec, MAX_PATH_HOPS, PathSpec, PatternSpec, Projection, SearchSpec,
};
use crate::graph::studio::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, StudioSchema, TypeId,
};
use crate::graph::studio::target::StudioTarget;
use serde_json::Value;

/// A node type bound to a SQL alias.
#[derive(Clone)]
pub struct NodeRef<'a> {
    pub alias: String,
    pub def: &'a NodeTypeDef,
    pub ident: Ident,
}

impl<'a> NodeRef<'a> {
    pub fn new(alias: impl Into<String>, def: &'a NodeTypeDef) -> Result<Self, CompileError> {
        Ok(Self {
            alias: alias.into(),
            def,
            ident: node_ident(def)?,
        })
    }

    pub fn table(&self, f: Flavor) -> Result<String, CompileError> {
        Ok(match &self.def.source {
            NodeSource::Table { table } | NodeSource::SqlServerNode { table } => {
                f.quote_table(table)
            }
            NodeSource::Query { sql, .. } => format!("({sql})"),
            _ => {
                return Err(CompileError::Invalid(format!(
                    "`{}` is not a table",
                    self.def.id
                )));
            }
        })
    }

    pub fn aliased(&self, f: Flavor) -> Result<String, CompileError> {
        Ok(format!("{} {}", self.table(f)?, self.alias))
    }

    pub fn col(&self, f: Flavor, name: &str) -> Result<String, CompileError> {
        let p = property(&self.def.id, &self.def.properties, name)?;
        Ok(format!("{}.{}", self.alias, f.quote_ident(&p.name)))
    }

    pub fn key_exprs(&self, f: Flavor) -> Result<Vec<String>, CompileError> {
        Ok(match &self.ident {
            Ident::Columns(cols) => cols
                .iter()
                .map(|c| self.col(f, c))
                .collect::<Result<_, _>>()?,
            _ => vec![format!("GRAPH_ID_FROM_NODE_ID({}.$node_id)", self.alias)],
        })
    }

    pub fn key_tags(&self) -> Vec<char> {
        match &self.ident {
            Ident::Columns(cols) => cols.iter().map(|c| key_tag(self.def.property(c))).collect(),
            _ => vec!['x'],
        }
    }

    pub fn key_type(&self, i: usize) -> Option<String> {
        match &self.ident {
            Ident::Columns(cols) => cols
                .get(i)
                .and_then(|c| self.def.property(c))
                .and_then(|p| p.data_type.clone()),
            _ => None,
        }
    }

    /// Conditions pinning this alias to one key.
    pub fn key_conds(
        &self,
        f: Flavor,
        ctx: &mut Ctx,
        key: &[KeyValue],
    ) -> Result<Vec<String>, CompileError> {
        match &self.ident {
            Ident::Columns(_) => {
                let exprs = self.key_exprs(f)?;
                let mut out = Vec::new();
                for (i, (e, k)) in exprs.iter().zip(key).enumerate() {
                    let lit = ctx.key_lit(f, k, self.key_type(i).as_deref())?;
                    out.push(format!("{e} = {lit}"));
                }
                Ok(out)
            }
            _ => {
                let id = plan::opaque_graph_id(key)?;
                ctx.record(Value::from(id), "graph id");
                let NodeSource::SqlServerNode { table } = &self.def.source else {
                    return Err(CompileError::Invalid("not a node table".into()));
                };
                Ok(vec![format!(
                    "{}.$node_id = NODE_ID_FROM_PARTS(OBJECT_ID({}), {id})",
                    self.alias,
                    f.string_literal(&f.quote_table(table))
                )])
            }
        }
    }

    /// One condition matching any of `keys`.
    pub fn keys_cond(
        &self,
        f: Flavor,
        ctx: &mut Ctx,
        keys: &[&[KeyValue]],
    ) -> Result<String, CompileError> {
        if let ([key], _) = (keys, ()) {
            return Ok(self.key_conds(f, ctx, key)?.join(" AND "));
        }
        if matches!(self.ident, Ident::Columns(ref c) if c.len() == 1) {
            let e = self.key_exprs(f)?.remove(0);
            let mut lits = Vec::new();
            for k in keys {
                lits.push(ctx.key_lit(f, &k[0], self.key_type(0).as_deref())?);
            }
            return Ok(format!("{e} IN ({})", lits.join(", ")));
        }
        let mut groups = Vec::new();
        for k in keys {
            groups.push(format!("({})", self.key_conds(f, ctx, k)?.join(" AND ")));
        }
        Ok(format!("({})", groups.join(" OR ")))
    }

    pub fn token(&self, f: Flavor) -> Result<String, CompileError> {
        let comps: Vec<(String, char)> = self
            .key_exprs(f)?
            .into_iter()
            .zip(self.key_tags())
            .collect();
        Ok(sql_token(f, &node_token_prefix(&self.def.id.0), &comps))
    }

    pub fn not_null(&self, f: Flavor) -> Result<String, CompileError> {
        Ok(format!("{} IS NOT NULL", self.key_exprs(f)?.remove(0)))
    }
}

/// An edge type bound to a SQL alias (for edge tables and junctions).
pub struct EdgeRef<'a> {
    pub alias: String,
    pub def: &'a EdgeTypeDef,
}

impl<'a> EdgeRef<'a> {
    pub fn table_item(&self, f: Flavor, for_path: bool) -> Option<String> {
        match &self.def.kind {
            EdgeTypeKind::SqlServerEdge { table } => Some(format!(
                "{}{} {}",
                f.quote_table(table),
                if for_path { " FOR PATH" } else { "" },
                self.alias
            )),
            EdgeTypeKind::Junction { table, .. } => {
                Some(format!("{} {}", f.quote_table(table), self.alias))
            }
            _ => None,
        }
    }

    fn edge_col(&self, f: Flavor, name: &str) -> String {
        format!("{}.{}", self.alias, f.quote_ident(name))
    }

    pub fn key_exprs(&self, f: Flavor) -> Vec<(String, char)> {
        match edge_ident(self.def) {
            Ident::SqlServerGraphId => vec![(
                format!("GRAPH_ID_FROM_EDGE_ID({}.$edge_id)", self.alias),
                'x',
            )],
            Ident::Columns(cols) => cols
                .iter()
                .map(|c| {
                    let tag = key_tag(self.def.properties.iter().find(|p| &p.name == c));
                    (self.edge_col(f, c), tag)
                })
                .collect(),
            Ident::CypherId => Vec::new(),
        }
    }

    /// Edge properties (column on the edge alias), validated.
    pub fn prop(&self, f: Flavor, name: &str) -> Result<(String, Option<String>), CompileError> {
        match &self.def.kind {
            EdgeTypeKind::SqlServerEdge { .. } | EdgeTypeKind::Junction { .. } => {
                let p = property(&self.def.id, &self.def.properties, name)?;
                Ok((self.edge_col(f, &p.name), p.data_type.clone()))
            }
            _ => Err(CompileError::UnknownProperty {
                type_id: self.def.id.0.clone(),
                property: name.to_string(),
            }),
        }
    }

    pub fn shown_props(&self, wide: bool) -> Vec<&'a PropertyInfo> {
        match &self.def.kind {
            EdgeTypeKind::SqlServerEdge { .. } | EdgeTypeKind::Junction { .. } => {
                shown_properties(&self.def.properties, wide)
            }
            _ => Vec::new(),
        }
    }
}

/// How one hop joins its stored source alias to its stored target alias.
#[derive(Default)]
pub struct Hop {
    pub conds: Vec<String>,
    /// SQL Server `MATCH` element (`n0-(e0)->n1`).
    pub matches: Vec<String>,
}

/// Join conditions for `edge` from stored source `src` to stored target
/// `tgt`. Every FK column is used (G12); a NULL component never equals
/// anything, so it never makes an edge.
pub fn hop(
    f: Flavor,
    edge: &EdgeRef<'_>,
    src: &NodeRef<'_>,
    tgt: &NodeRef<'_>,
) -> Result<Hop, CompileError> {
    let mut h = Hop::default();
    match &edge.def.kind {
        EdgeTypeKind::ForeignKey {
            from_columns,
            to_columns,
            ..
        } => {
            if from_columns.len() != to_columns.len() || from_columns.is_empty() {
                return Err(CompileError::Invalid(format!(
                    "foreign key `{}` has mismatched columns",
                    edge.def.name
                )));
            }
            for (fc, tc) in from_columns.iter().zip(to_columns) {
                h.conds
                    .push(format!("{} = {}", tgt.col(f, tc)?, src.col(f, fc)?));
            }
        }
        EdgeTypeKind::Junction {
            source_columns,
            target_columns,
            ..
        } => {
            for (jc, sc) in source_columns {
                h.conds
                    .push(format!("{} = {}", edge.edge_col(f, jc), src.col(f, sc)?));
            }
            for (jc, tc) in target_columns {
                h.conds
                    .push(format!("{} = {}", tgt.col(f, tc)?, edge.edge_col(f, jc)));
            }
        }
        EdgeTypeKind::Join { on } => {
            for (a, b) in on {
                h.conds
                    .push(format!("{} = {}", src.col(f, a)?, tgt.col(f, b)?));
            }
        }
        EdgeTypeKind::SqlServerEdge { .. } => {
            h.matches
                .push(format!("{}-({})->{}", src.alias, edge.alias, tgt.alias));
        }
        _ => {
            return Err(CompileError::Invalid(format!(
                "`{}` is not a SQL relationship",
                edge.def.id
            )));
        }
    }
    Ok(h)
}

/// The SELECT list and the mapping that reads it, built together.
#[derive(Default)]
pub struct Proj {
    pub cols: Vec<String>,
    pub mapping: RowMapping,
}

impl Proj {
    pub fn node(
        &mut self,
        f: Flavor,
        n: &NodeRef<'_>,
        user_alias: &str,
        props: &[&PropertyInfo],
    ) -> Result<(), CompileError> {
        let mut key_columns = Vec::new();
        for (i, e) in n.key_exprs(f)?.into_iter().enumerate() {
            let c = format!("{}_k{i}", n.alias);
            self.cols.push(format!("{e} AS {c}"));
            key_columns.push(c);
        }
        let mut properties = Vec::new();
        let mut caption_column = None;
        for (i, p) in props.iter().enumerate() {
            let c = format!("{}_p{i}", n.alias);
            self.cols.push(format!("{} AS {c}", n.col(f, &p.name)?));
            if n.def.caption.as_deref() == Some(p.name.as_str()) {
                caption_column = Some(c.clone());
            }
            properties.push((p.name.clone(), c));
        }
        if caption_column.is_none()
            && let Some(cap) = &n.def.caption
            && let Ok(p) = property(&n.def.id, &n.def.properties, cap)
        {
            let c = format!("{}_c", n.alias);
            self.cols.push(format!("{} AS {c}", n.col(f, &p.name)?));
            caption_column = Some(c);
        }
        self.mapping.nodes.push(NodeColumns {
            alias: user_alias.to_string(),
            type_id: Some(n.def.id.clone()),
            type_column: None,
            key_columns,
            opaque_key: n.ident.is_opaque(),
            caption_column,
            properties,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn edge(
        &mut self,
        f: Flavor,
        e: &EdgeRef<'_>,
        user_alias: &str,
        source_alias: &str,
        target_alias: &str,
        props: &[&PropertyInfo],
        extra_props: Vec<(String, String)>,
    ) -> Result<(), CompileError> {
        let mut key_columns = Vec::new();
        for (i, (expr, _)) in e.key_exprs(f).into_iter().enumerate() {
            let c = format!("{}_k{i}", e.alias);
            self.cols.push(format!("{expr} AS {c}"));
            key_columns.push(c);
        }
        let mut properties = Vec::new();
        for (i, p) in props.iter().enumerate() {
            let c = format!("{}_p{i}", e.alias);
            self.cols.push(format!("{} AS {c}", e.prop(f, &p.name)?.0));
            properties.push((p.name.clone(), c));
        }
        for (name, expr) in extra_props {
            let c = format!("{}_r{}", e.alias, properties.len());
            self.cols.push(format!("{expr} AS {c}"));
            properties.push((name, c));
        }
        self.mapping.edges.push(EdgeColumns {
            alias: user_alias.to_string(),
            type_id: Some(e.def.id.clone()),
            type_column: None,
            source_alias: source_alias.to_string(),
            target_alias: target_alias.to_string(),
            opaque_key: matches!(edge_ident(e.def), Ident::SqlServerGraphId),
            key_columns,
            properties,
            is_virtual: edge_is_virtual(e.def),
        });
        Ok(())
    }

    /// Column names of the node keys projected for `alias`.
    pub fn key_cols_of(&self, alias: &str) -> Vec<String> {
        self.mapping
            .nodes
            .iter()
            .filter(|n| n.alias == alias)
            .flat_map(|n| n.key_columns.clone())
            .collect()
    }
}

/// One SELECT, with the flavor's row limit.
pub struct Select {
    pub cols: Vec<String>,
    pub from: String,
    pub conds: Vec<String>,
    pub order: Vec<String>,
    pub limit: Option<(u32, u32)>,
}

impl Select {
    pub fn render(&self, f: Flavor) -> String {
        let mut s = String::from("SELECT ");
        if let Some((rows, offset)) = self.limit
            && f.uses_top(offset)
        {
            s.push_str(&format!("TOP ({rows}) "));
        }
        s.push_str(&self.cols.join(",\n       "));
        s.push_str("\nFROM ");
        s.push_str(&self.from);
        if !self.conds.is_empty() {
            s.push_str("\nWHERE ");
            s.push_str(&self.conds.join("\n  AND "));
        }
        if !self.order.is_empty() {
            s.push_str("\nORDER BY ");
            s.push_str(&self.order.join(", "));
        }
        if let Some((rows, offset)) = self.limit {
            let clause = f.limit_clause(rows, offset);
            if !clause.is_empty() {
                s.push('\n');
                s.push_str(&clause);
            }
        }
        s
    }
}

/// Wrap `inner` so each partition keeps its first `rows` rows after
/// `offset` (ROW_NUMBER; per-node limits over several expanded nodes).
pub fn partitioned(
    f: Flavor,
    inner: &Select,
    partition: &[String],
    inner_order: &[String],
    outer_order: &[String],
    rows: u32,
    offset: u32,
) -> String {
    let mut cols = inner.cols.clone();
    cols.push(format!(
        "ROW_NUMBER() OVER (PARTITION BY {} ORDER BY {}) AS rn",
        partition.join(", "),
        inner_order.join(", ")
    ));
    let body = Select {
        cols,
        from: inner.from.clone(),
        conds: inner.conds.clone(),
        order: Vec::new(),
        limit: None,
    }
    .render(f);
    let indented = body.replace('\n', "\n  ");
    let lo = if offset > 0 {
        format!("q.rn > {offset} AND ")
    } else {
        String::new()
    };
    let _ = f;
    format!(
        "SELECT q.*\nFROM (\n  {indented}\n) q\nWHERE {lo}q.rn <= {}\nORDER BY {}",
        offset + rows,
        outer_order
            .iter()
            .map(|c| format!("q.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// Predicate syntax over SQL aliases.
pub struct SqlSyntax<'s, 'a> {
    pub f: Flavor,
    pub nodes: &'s [(String, NodeRef<'a>)],
    pub edges: &'s [(String, EdgeRef<'a>)],
}

impl PredicateSyntax for SqlSyntax<'_, '_> {
    fn property(&self, alias: &str, prop: &str) -> Result<(String, Option<String>), CompileError> {
        if let Some((_, n)) = self.nodes.iter().find(|(a, _)| a == alias) {
            let p = property(&n.def.id, &n.def.properties, prop)?;
            return Ok((n.col(self.f, &p.name)?, p.data_type.clone()));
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

pub fn like_sql(
    f: Flavor,
    ctx: &mut Ctx,
    expr: &str,
    text: &str,
    contains: bool,
) -> Result<String, CompileError> {
    let text = if f.ilike_lowers_pattern() {
        text.to_lowercase()
    } else {
        text.to_string()
    };
    let body = f.like_escape(&text);
    let pattern = if contains {
        format!("%{body}%")
    } else {
        format!("{body}%")
    };
    let lit = ctx.lit(f, &Value::String(pattern), Some("text"))?;
    Ok(f.ilike(expr, &lit))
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

pub struct SqlGen<'a> {
    pub schema: &'a StudioSchema,
    pub target: &'a StudioTarget,
    pub f: Flavor,
}

impl<'a> SqlGen<'a> {
    pub fn search(&self, spec: &SearchSpec) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        let def = plan::node_type(self.schema, &spec.node_type)?;
        let n = NodeRef::new("n0", def)?;
        let mut ctx = Ctx::default();
        let mut conds = Vec::new();
        if let Some(key) = &spec.key {
            plan::check_key_arity(def, &n.ident, key)?;
            conds.extend(n.key_conds(f, &mut ctx, key)?);
        }
        if let Some(p) = &spec.filter {
            let nodes = [(String::new(), n.clone())];
            let syn = SqlSyntax {
                f,
                nodes: &nodes,
                edges: &[],
            };
            conds.push(render_predicate(p, &syn, &mut ctx)?);
        }
        let mut proj = Proj::default();
        proj.node(f, &n, "n", &shown_properties(&def.properties, false))?;
        let rows = spec.limits.rows.max(1);
        proj.mapping.row_limit = Some(rows);
        let sql = Select {
            cols: proj.cols,
            from: n.aliased(f)?,
            conds,
            order: n.key_exprs(f)?,
            limit: Some((rows + 1, spec.limits.offset)),
        }
        .render(f);
        Ok(finish(sql, ctx, proj.mapping, Some(rows + 1)))
    }

    pub fn fetch(
        &self,
        def: &'a NodeTypeDef,
        nodes: &[&NodeIdentity],
        spec: &FetchSpec,
    ) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        let n = NodeRef::new("n0", def)?;
        let mut ctx = Ctx::default();
        let keys: Vec<&[KeyValue]> = nodes.iter().map(|i| i.key.as_slice()).collect();
        let cond = n.keys_cond(f, &mut ctx, &keys)?;
        let mut proj = Proj::default();
        proj.node(f, &n, "n", &shown_properties(&def.properties, spec.wide))?;
        let sql = Select {
            cols: proj.cols,
            from: n.aliased(f)?,
            conds: vec![cond],
            order: n.key_exprs(f)?,
            limit: None,
        }
        .render(f);
        Ok(finish(sql, ctx, proj.mapping, None))
    }

    /// Edge types of the SQL adapter that may touch `def`.
    fn touching(
        &self,
        def: &NodeTypeDef,
        only: &[TypeId],
    ) -> Result<Vec<&'a EdgeTypeDef>, CompileError> {
        let mut out = Vec::new();
        if only.is_empty() {
            for e in self.schema.edge_types_touching(&def.id) {
                if plan::edge_adapter(e, self.target).ok() == Some(plan::Adapter::Sql)
                    && !self.schema.is_junction_leg(e, &def.id)
                {
                    out.push(e);
                }
            }
        } else {
            for id in only {
                let e = plan::edge_type(self.schema, id)?;
                if plan::edge_adapter(e, self.target)? == plan::Adapter::Sql {
                    out.push(e);
                }
            }
        }
        Ok(out)
    }

    /// Neighbour node types of `edge` seen from `root` in one direction.
    fn neighbours(
        &self,
        edge: &EdgeTypeDef,
        root: &TypeId,
        outgoing: bool,
    ) -> Vec<&'a NodeTypeDef> {
        match plan::neighbour_types(edge, root, outgoing) {
            Some(ids) => ids
                .iter()
                .filter_map(|id| self.schema.node_type(id))
                .collect(),
            // Unconstrained SQL Server edge: any node table, root's own
            // type included.
            None if matches!(edge.kind, EdgeTypeKind::SqlServerEdge { .. }) => self
                .schema
                .node_types
                .iter()
                .filter(|n| matches!(n.source, NodeSource::SqlServerNode { .. }))
                .collect(),
            None => Vec::new(),
        }
    }

    pub fn count(&self, spec: &CountSpec<'_>) -> Result<Option<CompiledQuery>, CompileError> {
        let f = self.f;
        let (def, _) = check_identity(self.schema, spec.node)?;
        let mut ctx = Ctx::default();
        let mut parts = Vec::new();
        for edge in self.touching(def, &[])? {
            for &out in plan::directions(spec.direction) {
                let nbrs = self.neighbours(edge, &def.id, out);
                let native = matches!(edge.kind, EdgeTypeKind::SqlServerEdge { .. });
                if nbrs.is_empty()
                    || (!native && plan::neighbour_types(edge, &def.id, out).is_none())
                {
                    continue;
                }
                let root = NodeRef::new("n0", def)?;
                let e = EdgeRef {
                    alias: "e0".into(),
                    def: edge,
                };
                let mut conds = root.key_conds(f, &mut ctx, &spec.node.key)?;
                let mut from = vec![root.aliased(f)?];
                let type_lit = f.string_literal(&edge.id.0);
                let skip_loops =
                    spec.direction == crate::graph::studio::ir::Direction::Both && !out;
                if native {
                    // Count stored edges directly, endpoints resolved or not.
                    let (here, _) = if out {
                        ("$from_id", "$to_id")
                    } else {
                        ("$to_id", "$from_id")
                    };
                    from.push(e.table_item(f, false).expect("edge table"));
                    conds.insert(0, format!("e0.{here} = n0.$node_id"));
                    if skip_loops {
                        conds.push("e0.$from_id <> e0.$to_id".into());
                    }
                } else {
                    let Some(nbr) = nbrs.first() else { continue };
                    let n1 = NodeRef::new("n1", nbr)?;
                    from.push(n1.aliased(f)?);
                    if let Some(t) = e.table_item(f, false) {
                        from.push(t);
                    }
                    let h = if out {
                        hop(f, &e, &root, &n1)?
                    } else {
                        hop(f, &e, &n1, &root)?
                    };
                    conds.splice(0..0, h.conds);
                    if skip_loops && nbr.id == def.id {
                        let a = root.key_exprs(f)?;
                        let b = n1.key_exprs(f)?;
                        let same: Vec<String> = a
                            .iter()
                            .zip(&b)
                            .map(|(x, y)| format!("{x} = {y}"))
                            .collect();
                        conds.push(format!("NOT ({})", same.join(" AND ")));
                    }
                }
                parts.push(
                    Select {
                        cols: vec![
                            format!("{type_lit} AS edge_type"),
                            "COUNT(*) AS cnt".to_string(),
                        ],
                        from: from.join(", "),
                        conds,
                        order: Vec::new(),
                        limit: None,
                    }
                    .render(f),
                );
            }
        }
        if parts.is_empty() {
            return Ok(None);
        }
        let mapping = RowMapping {
            count_columns: Some(("edge_type".into(), "cnt".into())),
            ..RowMapping::default()
        };
        Ok(Some(finish(
            parts.join("\nUNION ALL\n"),
            ctx,
            mapping,
            None,
        )))
    }

    /// Expand nodes of one type through the SQL edge types.
    pub fn expand(
        &self,
        def: &'a NodeTypeDef,
        roots: &[&NodeIdentity],
        spec: &ExpandSpec,
    ) -> Result<Vec<CompiledQuery>, CompileError> {
        let mut out = Vec::new();
        for edge in self.touching(def, &spec.edge_types)? {
            for &outgoing in plan::directions(spec.direction) {
                let mut nbrs = self.neighbours(edge, &def.id, outgoing);
                if !spec.target_types.is_empty() {
                    nbrs.retain(|n| spec.target_types.contains(&n.id));
                }
                if nbrs.is_empty() {
                    continue;
                }
                out.push(self.expand_one(def, roots, edge, outgoing, &nbrs, spec)?);
            }
        }
        Ok(out)
    }

    fn expand_one(
        &self,
        def: &'a NodeTypeDef,
        roots: &[&NodeIdentity],
        edge: &'a EdgeTypeDef,
        outgoing: bool,
        nbrs: &[&'a NodeTypeDef],
        spec: &ExpandSpec,
    ) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        let mut ctx = Ctx::default();
        let root = NodeRef::new("n0", def)?;
        let e = EdgeRef {
            alias: "e0".into(),
            def: edge,
        };
        let native = matches!(edge.kind, EdgeTypeKind::SqlServerEdge { .. });
        let unconstrained = native && !edge.endpoints_known();
        let untrusted_fk = matches!(edge.kind, EdgeTypeKind::ForeignKey { trusted: false, .. });
        let nrefs: Vec<NodeRef<'a>> = nbrs
            .iter()
            .enumerate()
            .map(|(i, d)| NodeRef::new(format!("n{}", i + 1), d))
            .collect::<Result<_, _>>()?;
        let user = |i: usize| {
            if i == 0 {
                "nbr".to_string()
            } else {
                format!("nbr{}", i + 1)
            }
        };

        let keys: Vec<&[KeyValue]> = roots.iter().map(|r| r.key.as_slice()).collect();
        let mut conds = vec![root.keys_cond(f, &mut ctx, &keys)?];
        let from;
        let left_join = nrefs.len() > 1 || unconstrained || (untrusted_fk && outgoing);
        if !left_join {
            let n1 = &nrefs[0];
            let mut items = vec![root.aliased(f)?];
            if let Some(t) = e.table_item(f, false) {
                items.push(t);
            }
            items.push(n1.aliased(f)?);
            from = items.join(", ");
            let h = if outgoing {
                hop(f, &e, &root, n1)?
            } else {
                hop(f, &e, n1, &root)?
            };
            if !h.matches.is_empty() {
                conds.insert(0, format!("MATCH({})", h.matches.join(" AND ")));
            }
            conds.splice(0..0, h.conds);
        } else if native {
            // Pseudo-column joins so every candidate node table is probed
            // and an endpoint found in none of them is reported (G35).
            let (here, there) = if outgoing {
                ("$from_id", "$to_id")
            } else {
                ("$to_id", "$from_id")
            };
            let mut s = format!(
                "{}\nJOIN {} ON e0.{here} = n0.$node_id",
                root.aliased(f)?,
                e.table_item(f, false).expect("edge table")
            );
            for n in &nrefs {
                s.push_str(&format!(
                    "\nLEFT JOIN {} ON {}.$node_id = e0.{there}",
                    n.aliased(f)?,
                    n.alias
                ));
            }
            from = s;
            if unconstrained {
                ctx.note(format!(
                    "`{}` has no edge constraint, so every node table is checked; endpoints found in none of them are listed as unresolved.",
                    edge.name
                ));
            }
        } else {
            // Untrusted FK, outgoing: the referenced row may be missing.
            let EdgeTypeKind::ForeignKey {
                from_columns,
                to_columns,
                ..
            } = &edge.kind
            else {
                unreachable!("only untrusted foreign keys take this branch")
            };
            let n1 = &nrefs[0];
            let on: Vec<String> = from_columns
                .iter()
                .zip(to_columns)
                .map(|(fc, tc)| Ok(format!("{} = {}", n1.col(f, tc)?, root.col(f, fc)?)))
                .collect::<Result<_, CompileError>>()?;
            from = format!(
                "{}\nLEFT JOIN {} ON {}",
                root.aliased(f)?,
                n1.aliased(f)?,
                on.join(" AND ")
            );
            for fc in from_columns {
                conds.push(format!("{} IS NOT NULL", root.col(f, fc)?));
            }
            ctx.note(format!(
                "`{}` is not enforced (disabled or untrusted), so references to missing rows are listed as unresolved.",
                edge.name
            ));
        }

        // Database filter on the neighbour (alias "").
        if let Some(p) = &spec.filter {
            let mut alts = Vec::new();
            let mut last_err = None;
            for n in &nrefs {
                let nodes = [(String::new(), n.clone())];
                let syn = SqlSyntax {
                    f,
                    nodes: &nodes,
                    edges: &[],
                };
                let mut trial = Ctx::default();
                match render_predicate(p, &syn, &mut trial) {
                    Ok(_) => {
                        let text = render_predicate(p, &syn, &mut ctx)?;
                        if nrefs.len() > 1 {
                            alts.push(format!("({} AND ({text}))", n.not_null(f)?));
                        } else {
                            alts.push(text);
                        }
                    }
                    Err(err) => last_err = Some(err),
                }
            }
            if alts.is_empty() {
                return Err(
                    last_err.unwrap_or_else(|| CompileError::Invalid("empty filter".into()))
                );
            }
            conds.push(if alts.len() == 1 {
                alts.remove(0)
            } else {
                format!("({})", alts.join(" OR "))
            });
        }

        let mut proj = Proj::default();
        proj.node(f, &root, "n", &[])?;
        for (i, n) in nrefs.iter().enumerate() {
            proj.node(f, n, &user(i), &shown_properties(&n.def.properties, false))?;
        }
        let extra: Vec<(String, String)> = match &edge.kind {
            EdgeTypeKind::ForeignKey { from_columns, .. } => {
                let holder = if outgoing { &root } else { &nrefs[0] };
                from_columns
                    .iter()
                    .map(|c| Ok((c.clone(), holder.col(f, c)?)))
                    .collect::<Result<_, CompileError>>()?
            }
            _ => Vec::new(),
        };
        for (i, n) in nrefs.iter().enumerate() {
            let _ = n;
            let (s, t) = if outgoing {
                ("n".to_string(), user(i))
            } else {
                (user(i), "n".to_string())
            };
            // Edge columns are projected once; later candidates reuse them.
            if i == 0 {
                proj.edge(f, &e, "e", &s, &t, &e.shown_props(false), extra.clone())?;
            } else {
                let first = proj.mapping.edges[0].clone();
                proj.mapping.edges.push(EdgeColumns {
                    source_alias: s,
                    target_alias: t,
                    ..first
                });
            }
        }

        let rows = spec.limits.rows.max(1);
        let offset = spec.limits.offset;
        let mut order_inner: Vec<String> = Vec::new();
        for n in &nrefs {
            order_inner.extend(n.key_exprs(f)?);
        }
        order_inner.extend(e.key_exprs(f).into_iter().map(|(x, _)| x));
        let mut order_outer: Vec<String> = proj.key_cols_of("n");
        for i in 0..nrefs.len() {
            order_outer.extend(proj.key_cols_of(&user(i)));
        }
        order_outer.extend(proj.mapping.edges[0].key_columns.clone());
        proj.mapping.row_limit = Some(rows);
        proj.mapping.limit_partition = Some("n".into());
        ctx.note(format!(
            "At most {rows} neighbours per node through `{}`; one more is requested to detect truncation.",
            edge.name
        ));
        let select = Select {
            cols: proj.cols.clone(),
            from,
            conds,
            order: order_inner.clone(),
            limit: Some((rows + 1, offset)),
        };
        let sql = if roots.len() > 1 {
            if !f.has_window_functions() {
                return Err(CompileError::Unsupported(
                    "expanding several nodes at once".into(),
                    "this engine has no window functions; expand one node at a time".into(),
                ));
            }
            partitioned(
                f,
                &select,
                &root.key_exprs(f)?,
                &order_inner,
                &order_outer,
                rows + 1,
                offset,
            )
        } else {
            select.render(f)
        };
        Ok(finish(sql, ctx, proj.mapping, Some(rows + 1)))
    }

    /// A fixed-length pattern whose hops are all SQL (relational and/or
    /// SQL Server native).
    pub fn pattern(&self, spec: &PatternSpec) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        let mut ctx = Ctx::default();
        let mut nodes: Vec<(String, NodeRef<'a>)> = Vec::new();
        for (i, pn) in spec.nodes.iter().enumerate() {
            let def = plan::node_type(self.schema, &pn.node_type)?;
            nodes.push((pn.alias.clone(), NodeRef::new(format!("n{i}"), def)?));
        }
        let mut edges: Vec<(String, EdgeRef<'a>)> = Vec::new();
        let mut conds = Vec::new();
        let mut matches = Vec::new();
        let mut from: Vec<String> = Vec::new();
        for (_, n) in &nodes {
            from.push(n.aliased(f)?);
        }
        for (i, pe) in spec.edges.iter().enumerate() {
            let def = plan::edge_type(self.schema, &pe.edge_type)?;
            let e = EdgeRef {
                alias: format!("e{i}"),
                def,
            };
            let (src, tgt) = plan::stored_ends(pe)?;
            let s = &nodes.iter().find(|(a, _)| a == src).expect("validated").1;
            let t = &nodes.iter().find(|(a, _)| a == tgt).expect("validated").1;
            if let Some(item) = e.table_item(f, false) {
                from.push(item);
            }
            let h = hop(f, &e, s, t)?;
            conds.extend(h.conds);
            matches.extend(h.matches);
            edges.push((pe.alias.clone(), e));
        }
        if !matches.is_empty() {
            conds.insert(0, format!("MATCH({})", matches.join(" AND ")));
        }
        for pn in &spec.nodes {
            if let Some(id) = &pn.identity {
                let n = &nodes.iter().find(|(a, _)| a == &pn.alias).expect("node").1;
                conds.extend(n.key_conds(f, &mut ctx, &id.key)?);
            }
        }
        if let Some(p) = &spec.filter {
            let syn = SqlSyntax {
                f,
                nodes: &nodes,
                edges: &edges,
            };
            conds.push(render_predicate(p, &syn, &mut ctx)?);
        }
        let mut proj = Proj::default();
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
        for (ua, n) in &nodes {
            let props: Vec<&PropertyInfo> = match &spec.projection {
                Projection::Elements => shown_properties(&n.def.properties, false),
                Projection::Properties(_) => chosen(ua)
                    .iter()
                    .map(|p| property(&n.def.id, &n.def.properties, p))
                    .collect::<Result<_, _>>()?,
            };
            proj.node(f, n, ua, &props)?;
        }
        for ((ua, e), pe) in edges.iter().zip(&spec.edges) {
            let (src, tgt) = plan::stored_ends(pe)?;
            let props: Vec<&PropertyInfo> = match &spec.projection {
                Projection::Elements => e.shown_props(false),
                Projection::Properties(_) => chosen(ua)
                    .iter()
                    .map(|p| property(&e.def.id, &e.def.properties, p))
                    .collect::<Result<_, _>>()?,
            };
            proj.edge(f, e, ua, src, tgt, &props, Vec::new())?;
        }
        let rows = spec.limits.rows.max(1);
        proj.mapping.row_limit = Some(rows);
        let mut order = Vec::new();
        for (_, n) in &nodes {
            order.extend(n.key_exprs(f)?);
        }
        for (_, e) in &edges {
            order.extend(e.key_exprs(f).into_iter().map(|(x, _)| x));
        }
        let sql = Select {
            cols: proj.cols,
            from: from.join(", "),
            conds,
            order,
            limit: Some((rows + 1, spec.limits.offset)),
        }
        .render(f);
        Ok(finish(sql, ctx, proj.mapping, Some(rows + 1)))
    }

    /// Hop selects `(src, dst, et)` for the generic path walk.
    pub fn path_hops(
        &self,
        edge: &'a EdgeTypeDef,
        dirs: &[bool],
    ) -> Result<Vec<String>, CompileError> {
        let f = self.f;
        let t = |x: String| f.cast_text(&x);
        let mut out = Vec::new();
        let e = EdgeRef {
            alias: "e".into(),
            def: edge,
        };
        let native = matches!(edge.kind, EdgeTypeKind::SqlServerEdge { .. });
        for &forward in dirs {
            let etok = sql_token(f, &edge_token_prefix(&edge.id.0, !forward), &e.key_exprs(f));
            if native && !edge.endpoints_known() {
                let cands: Vec<&NodeTypeDef> = self
                    .schema
                    .node_types
                    .iter()
                    .filter(|n| matches!(n.source, NodeSource::SqlServerNode { .. }))
                    .collect();
                let mut from = e.table_item(f, false).expect("edge table");
                let mut a_toks = Vec::new();
                let mut b_toks = Vec::new();
                for (i, d) in cands.iter().enumerate() {
                    let a = NodeRef::new(format!("a{i}"), d)?;
                    let b = NodeRef::new(format!("b{i}"), d)?;
                    from.push_str(&format!(
                        "\n  LEFT JOIN {} ON a{i}.$node_id = e.$from_id\n  LEFT JOIN {} ON b{i}.$node_id = e.$to_id",
                        a.aliased(f)?,
                        b.aliased(f)?
                    ));
                    a_toks.push(a.token(f)?);
                    b_toks.push(b.token(f)?);
                }
                let coalesce = |v: &[String]| format!("COALESCE({})", v.join(", "));
                let (src, dst) = if forward {
                    (coalesce(&a_toks), coalesce(&b_toks))
                } else {
                    (coalesce(&b_toks), coalesce(&a_toks))
                };
                out.push(format!(
                    "SELECT {} AS src, {} AS dst, {} AS et\n  FROM {from}",
                    t(src),
                    t(dst),
                    t(etok.clone())
                ));
                continue;
            }
            for (s_id, t_id) in &edge.endpoints {
                let sd = plan::node_type(self.schema, s_id)?;
                let td = plan::node_type(self.schema, t_id)?;
                let a = NodeRef::new("a", sd)?;
                let b = NodeRef::new("b", td)?;
                let h = hop(f, &e, &a, &b)?;
                let mut conds = h.conds;
                if !h.matches.is_empty() {
                    conds.insert(0, format!("MATCH({})", h.matches.join(" AND ")));
                }
                let mut items = vec![a.aliased(f)?];
                if let Some(it) = e.table_item(f, false) {
                    items.push(it);
                }
                items.push(b.aliased(f)?);
                let (src, dst) = if forward {
                    (a.token(f)?, b.token(f)?)
                } else {
                    (b.token(f)?, a.token(f)?)
                };
                let mut s = format!(
                    "SELECT {} AS src, {} AS dst, {} AS et\n  FROM {}",
                    t(src),
                    t(dst),
                    t(etok.clone()),
                    items.join(", ")
                );
                if !conds.is_empty() {
                    s.push_str(&format!("\n  WHERE {}", conds.join(" AND ")));
                }
                out.push(s);
            }
        }
        Ok(out)
    }

    /// SQL Server `SHORTEST_PATH` over one node table and one edge table.
    pub fn shortest_path_native(
        &self,
        spec: &PathSpec,
        edge: &'a EdgeTypeDef,
        def: &'a NodeTypeDef,
    ) -> Result<CompiledQuery, CompileError> {
        let f = self.f;
        let mut ctx = Ctx::default();
        let n0 = NodeRef::new("n0", def)?;
        let n1 = NodeRef::new("n1", def)?;
        let e = EdgeRef {
            alias: "e0".into(),
            def: edge,
        };
        let EdgeTypeKind::SqlServerEdge { table } = &edge.kind else {
            unreachable!("caller checked")
        };
        let NodeSource::SqlServerNode { table: ntable } = &def.source else {
            unreachable!("caller checked")
        };
        let forward = spec.direction == crate::graph::studio::ir::Direction::Outgoing;
        let arrow = if forward {
            "n0(-(e0)->n1)"
        } else {
            "n0(<-(e0)-n1)"
        };
        let etok = sql_token(f, &edge_token_prefix(&edge.id.0, !forward), &e.key_exprs(f));
        let mut cols = vec![
            format!(
                "CONCAT({}, N';', STRING_AGG({}, N';') WITHIN GROUP (GRAPH PATH)) AS path_nodes",
                n0.token(f)?,
                n1.token(f)?
            ),
            format!("STRING_AGG({etok}, N';') WITHIN GROUP (GRAPH PATH) AS path_edges"),
            format!(
                "COUNT({}) WITHIN GROUP (GRAPH PATH) AS hops",
                n1.key_exprs(f)?.remove(0)
            ),
        ];
        let mut outer = Vec::new();
        for (i, k) in n1.key_exprs(f)?.iter().enumerate() {
            cols.push(format!(
                "LAST_VALUE({k}) WITHIN GROUP (GRAPH PATH) AS last_k{i}"
            ));
        }
        let mut conds = vec![format!(
            "MATCH(SHORTEST_PATH({arrow}{{1,{}}}))",
            spec.max_hops
        )];
        conds.extend(n0.key_conds(f, &mut ctx, &spec.from.key)?);
        let to_key: Vec<String> = match &n1.ident {
            Ident::Columns(_) => spec
                .to
                .key
                .iter()
                .enumerate()
                .map(|(i, k)| ctx.key_lit(f, k, n1.key_type(i).as_deref()))
                .collect::<Result<_, _>>()?,
            _ => {
                let id = plan::opaque_graph_id(&spec.to.key)?;
                ctx.record(Value::from(id), "graph id");
                vec![id.to_string()]
            }
        };
        for (i, lit) in to_key.iter().enumerate() {
            outer.push(format!("q.last_k{i} = {lit}"));
        }
        let inner = Select {
            cols,
            from: format!(
                "{} n0, {} FOR PATH e0, {} FOR PATH n1",
                f.quote_table(ntable),
                f.quote_table(table),
                f.quote_table(ntable)
            ),
            conds,
            order: Vec::new(),
            limit: None,
        }
        .render(f)
        .replace('\n', "\n  ");
        let sql = format!(
            "SELECT TOP (1) q.path_nodes, q.path_edges, q.hops\nFROM (\n  {inner}\n) q\nWHERE {}\nORDER BY q.hops",
            outer.join(" AND ")
        );
        ctx.note(
            "SHORTEST_PATH returns one path per pair even when several paths are equally short; which one is up to the server.",
        );
        ctx.note("Paths count hops; edge weights are not considered.");
        let mut mapping = path_mapping(&[edge]);
        mapping.row_limit = Some(1);
        Ok(finish(sql, ctx, mapping, None))
    }
}

/// Edge type declarations the path mapping needs (virtual or native).
pub fn path_mapping(edges: &[&EdgeTypeDef]) -> RowMapping {
    RowMapping {
        path_node_keys_column: Some("path_nodes".into()),
        path_edge_keys_column: Some("path_edges".into()),
        edges: edges
            .iter()
            .map(|e| EdgeColumns {
                alias: format!("path:{}", e.id),
                type_id: Some(e.id.clone()),
                type_column: None,
                source_alias: String::new(),
                target_alias: String::new(),
                key_columns: Vec::new(),
                opaque_key: false,
                properties: Vec::new(),
                is_virtual: edge_is_virtual(e),
            })
            .collect(),
        ..RowMapping::default()
    }
}

/// The generic bounded walk over hop selects: a recursive CTE that never
/// revisits a node (simple paths), stops at `max_hops`, and returns the
/// path accumulators.
#[allow(clippy::too_many_arguments)]
pub fn recursive_walk(
    f: Flavor,
    spec: &PathSpec,
    hops: &[String],
    edges: &[&EdgeTypeDef],
    mut ctx: Ctx,
) -> Result<CompiledQuery, CompileError> {
    if !f.has_recursive_cte() {
        return Err(CompileError::Unsupported(
            "path search".into(),
            "this engine has no usable recursive queries".into(),
        ));
    }
    if hops.is_empty() {
        return Err(CompileError::Invalid(
            "no relationship type can connect these nodes".into(),
        ));
    }
    if spec.max_hops > MAX_PATH_HOPS {
        return Err(CompileError::TooDeep(MAX_PATH_HOPS));
    }
    let tt = f.text_type();
    let from_tok = literal_token(&spec.from.type_id, &spec.from.key);
    let to_tok = literal_token(&spec.to.type_id, &spec.to.key);
    ctx.record(Value::String(from_tok.clone()), "path token");
    ctx.record(Value::String(to_tok.clone()), "path token");
    let from_lit = f.string_literal(&from_tok);
    let to_lit = f.string_literal(&to_tok);
    let semi = f.string_literal(";");
    let pos = f.position(
        &f.concat(&[semi.clone(), "h.dst".into(), semi.clone()]),
        &f.concat(&[semi.clone(), "w.pn".into(), semi.clone()]),
    );
    let cast = |x: &str| format!("CAST({x} AS {tt})");
    let hops_sql = hops.join("\n  UNION ALL\n  ");
    let rows = if spec.shortest {
        1
    } else {
        spec.limits.rows.max(1)
    };
    let fetch = Select {
        cols: vec![
            "w.pn AS path_nodes".into(),
            "w.pe AS path_edges".into(),
            "w.depth AS hops".into(),
        ],
        from: "walk w".into(),
        conds: vec![
            format!("w.node = {to_lit}"),
            format!("w.depth >= {}", spec.min_hops),
        ],
        order: vec!["w.depth".into(), "w.pn".into(), "w.pe".into()],
        limit: Some((if spec.shortest { 1 } else { rows + 1 }, spec.limits.offset)),
    }
    .render(f);
    let sql = format!(
        "{with} hops (src, dst, et) AS (\n  {hops_sql}\n),\nwalk (node, depth, pn, pe) AS (\n  SELECT {anchor_node}, 0, {anchor_pn}, {anchor_pe}{dual}\n  UNION ALL\n  SELECT {next_node}, w.depth + 1, {next_pn}, {next_pe}\n  FROM walk w, hops h\n  WHERE h.src = w.node\n    AND w.depth < {max}\n    AND (w.depth = 0 OR w.node <> {to_lit})\n    AND {pos} = 0\n)\n{fetch}",
        with = f.with_recursive(),
        anchor_node = cast(&from_lit),
        anchor_pn = cast(&from_lit),
        anchor_pe = cast(&f.string_literal("")),
        dual = f.dual(),
        next_node = cast("h.dst"),
        next_pn = cast(&f.concat(&["w.pn".into(), semi.clone(), "h.dst".into()])),
        next_pe = cast(&format!(
            "CASE WHEN w.depth = 0 THEN h.et ELSE {} END",
            f.concat(&["w.pe".into(), semi.clone(), "h.et".into()])
        )),
        max = spec.max_hops,
    );
    ctx.note(format!(
        "Paths are searched with a recursive query up to {} hops and never revisit a node.",
        spec.max_hops
    ));
    ctx.note(
        "The search reads every row of each relationship table at each hop; keep the hop limit small on large tables.",
    );
    if spec.shortest {
        ctx.note("Shortest by hop count; ties go to the lowest key sequence.");
    }
    let mut mapping = path_mapping(edges);
    mapping.row_limit = Some(rows);
    let probe = (!spec.shortest).then_some(rows + 1);
    Ok(finish(sql, ctx, mapping, probe))
}
