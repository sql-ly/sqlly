//! Routing (hybrid mode, §5.4): each request goes to the adapter its types
//! belong to. Expand and fetch split into one statement per type group and
//! relationship; a pattern runs as one statement or fails with
//! [`CompileError::MixedPattern`]; undirected pattern hops are expanded
//! into directed variants.

use super::cypher::CypherGen;
use super::pgq::PgqGen;
use super::plan::{self, Adapter, CountSpec, check_identity, sql_flavor};
use super::sql::SqlGen;
use super::{CompileError, CompiledQuery};
use crate::graph::studio::identity::NodeIdentity;
use crate::graph::studio::ir::{
    Direction, ExpandSpec, FetchSpec, MAX_PATH_HOPS, PathSpec, PatternSpec, StudioQuery,
};
use crate::graph::studio::schema::{EdgeTypeDef, EdgeTypeKind, NodeSource, StudioSchema, TypeId};
use crate::graph::studio::target::StudioTarget;
use sqlly_lang::graph::GraphDialect;
use std::collections::HashSet;

/// Most undirected hops one pattern may have (each doubles the statements).
const MAX_UNDIRECTED_HOPS: usize = 3;

pub fn compile(
    query: &StudioQuery,
    schema: &StudioSchema,
    target: &StudioTarget,
) -> Result<Vec<CompiledQuery>, CompileError> {
    let r = Router { schema, target };
    match query {
        StudioQuery::Search(spec) => {
            let def = plan::node_type(schema, &spec.node_type)?;
            Ok(vec![match plan::node_adapter(def, target)? {
                Adapter::Sql => r.sql()?.search(spec)?,
                Adapter::Pgq(d) => r.pgq(d)?.search(spec)?,
                Adapter::Cypher(d) => r.cypher(d).search(spec)?,
            }])
        }
        StudioQuery::Fetch(spec) => r.fetch(spec),
        StudioQuery::CountNeighbors { node, direction } => {
            let (def, _) = check_identity(schema, node)?;
            let spec = CountSpec {
                node,
                direction: *direction,
            };
            let q = match plan::node_adapter(def, target)? {
                Adapter::Sql => r.sql()?.count(&spec)?,
                Adapter::Pgq(d) => return r.pgq(d)?.count(&spec),
                Adapter::Cypher(d) => Some(r.cypher(d).count(&spec)?),
            };
            Ok(q.into_iter().collect())
        }
        StudioQuery::Expand(spec) => r.expand(spec),
        StudioQuery::Pattern(spec) => r.pattern(spec),
        StudioQuery::Path(spec) => r.path(spec),
    }
}

struct Router<'a> {
    schema: &'a StudioSchema,
    target: &'a StudioTarget,
}

impl<'a> Router<'a> {
    fn sql(&self) -> Result<SqlGen<'a>, CompileError> {
        Ok(SqlGen {
            schema: self.schema,
            target: self.target,
            f: sql_flavor(self.target)?,
        })
    }

    fn pgq(&self, dialect: GraphDialect) -> Result<PgqGen<'a>, CompileError> {
        Ok(PgqGen {
            schema: self.schema,
            f: sql_flavor(self.target)?,
            dialect,
        })
    }

    fn cypher(&self, dialect: GraphDialect) -> CypherGen<'a> {
        CypherGen {
            schema: self.schema,
            dialect,
        }
    }

    /// Group node identities by type, keeping first-seen order.
    fn by_type<'n>(
        &self,
        nodes: &'n [NodeIdentity],
    ) -> Result<Vec<(TypeId, Vec<&'n NodeIdentity>)>, CompileError> {
        let mut groups: Vec<(TypeId, Vec<&NodeIdentity>)> = Vec::new();
        for n in nodes {
            check_identity(self.schema, n)?;
            let t = TypeId(n.type_id.clone());
            match groups.iter_mut().find(|(g, _)| *g == t) {
                Some((_, v)) => {
                    if !v.contains(&n) {
                        v.push(n);
                    }
                }
                None => groups.push((t, vec![n])),
            }
        }
        Ok(groups)
    }

    fn fetch(&self, spec: &FetchSpec) -> Result<Vec<CompiledQuery>, CompileError> {
        let mut out = Vec::new();
        for (t, nodes) in self.by_type(&spec.nodes)? {
            let def = plan::node_type(self.schema, &t)?;
            out.push(match plan::node_adapter(def, self.target)? {
                Adapter::Sql => self.sql()?.fetch(def, &nodes, spec)?,
                Adapter::Pgq(d) => self.pgq(d)?.fetch(def, &nodes, spec)?,
                Adapter::Cypher(d) => self.cypher(d).fetch(def, &nodes, spec)?,
            });
        }
        Ok(out)
    }

    fn expand(&self, spec: &ExpandSpec) -> Result<Vec<CompiledQuery>, CompileError> {
        for t in &spec.edge_types {
            // An explicitly requested edge type the server cannot run is an
            // error, not a silent skip (G02).
            plan::edge_adapter(plan::edge_type(self.schema, t)?, self.target)?;
        }
        for t in &spec.target_types {
            plan::node_type(self.schema, t)?;
        }
        let mut out = Vec::new();
        for (t, roots) in self.by_type(&spec.from)? {
            let def = plan::node_type(self.schema, &t)?;
            let adapter = plan::node_adapter(def, self.target)?;
            // Only relationship types of this node's adapter can touch it.
            let mut sub = spec.clone();
            sub.edge_types = spec
                .edge_types
                .iter()
                .filter(|id| {
                    self.schema
                        .edge_type(id)
                        .and_then(|e| plan::edge_adapter(e, self.target).ok())
                        == Some(adapter)
                })
                .cloned()
                .collect();
            if !spec.edge_types.is_empty() && sub.edge_types.is_empty() {
                continue;
            }
            out.extend(match adapter {
                Adapter::Sql => self.sql()?.expand(def, &roots, &sub)?,
                Adapter::Pgq(d) => self.pgq(d)?.expand(def, &roots, &sub)?,
                Adapter::Cypher(d) => self.cypher(d).expand(def, &roots, &sub)?,
            });
        }
        if out.is_empty() {
            return Err(CompileError::Invalid(
                "no relationship type connects these nodes in that direction".into(),
            ));
        }
        Ok(out)
    }

    fn validate_pattern(&self, spec: &PatternSpec) -> Result<HashSet<Adapter>, CompileError> {
        let mut adapters = HashSet::new();
        let mut seen = HashSet::new();
        for n in &spec.nodes {
            if !seen.insert(n.alias.as_str()) {
                return Err(CompileError::Invalid(format!(
                    "`{}` is used twice in the pattern",
                    n.alias
                )));
            }
            let def = plan::node_type(self.schema, &n.node_type)?;
            if let Some(id) = &n.identity {
                let (d, _) = check_identity(self.schema, id)?;
                if d.id != def.id {
                    return Err(CompileError::Invalid(format!(
                        "`{}` is pinned to a `{}` node",
                        n.alias, d.id
                    )));
                }
            }
            adapters.insert(plan::node_adapter(def, self.target)?);
        }
        for e in &spec.edges {
            if !seen.insert(e.alias.as_str()) {
                return Err(CompileError::Invalid(format!(
                    "`{}` is used twice in the pattern",
                    e.alias
                )));
            }
            let def = plan::edge_type(self.schema, &e.edge_type)?;
            let node = |a: &str| {
                spec.nodes
                    .iter()
                    .find(|n| n.alias == a)
                    .map(|n| n.node_type.clone())
                    .ok_or_else(|| {
                        CompileError::Invalid(format!("`{a}` is not a node of the pattern"))
                    })
            };
            let (from, to) = (node(&e.from)?, node(&e.to)?);
            let ok = |s: &TypeId, t: &TypeId| !def.endpoints_known() || def.connects(s, t);
            let valid = match e.direction {
                Direction::Outgoing => ok(&from, &to),
                Direction::Incoming => ok(&to, &from),
                Direction::Both => ok(&from, &to) || ok(&to, &from),
            };
            if !valid {
                return Err(CompileError::InvalidEndpoints {
                    edge: def.id.0.clone(),
                    from: from.0,
                    to: to.0,
                });
            }
            adapters.insert(plan::edge_adapter(def, self.target)?);
        }
        // Connected: every node reachable from the first through edges.
        if let Some(first) = spec.nodes.first() {
            let mut reach: HashSet<&str> = HashSet::from([first.alias.as_str()]);
            loop {
                let before = reach.len();
                for e in &spec.edges {
                    if reach.contains(e.from.as_str()) || reach.contains(e.to.as_str()) {
                        reach.insert(&e.from);
                        reach.insert(&e.to);
                    }
                }
                if reach.len() == before {
                    break;
                }
            }
            if reach.len() != spec.nodes.len() {
                return Err(CompileError::Invalid(
                    "every node of a pattern must be connected to the others".into(),
                ));
            }
        } else {
            return Err(CompileError::Invalid("an empty pattern".into()));
        }
        Ok(adapters)
    }

    fn pattern(&self, spec: &PatternSpec) -> Result<Vec<CompiledQuery>, CompileError> {
        let adapters = self.validate_pattern(spec)?;
        let adapter = match adapters.iter().copied().collect::<Vec<_>>().as_slice() {
            [one] => *one,
            _ => {
                let names: Vec<&str> = adapters.iter().map(|a| a.describe()).collect();
                return Err(CompileError::MixedPattern(format!(
                    "{} (this pattern needs {}); split it into separate expansions",
                    self.target_name(),
                    names.join(" and ")
                )));
            }
        };
        let both: Vec<usize> = spec
            .edges
            .iter()
            .enumerate()
            .filter(|(_, e)| e.direction == Direction::Both)
            .map(|(i, _)| i)
            .collect();
        if both.len() > MAX_UNDIRECTED_HOPS {
            return Err(CompileError::Unsupported(
                format!("more than {MAX_UNDIRECTED_HOPS} undirected hops"),
                "give the other hops a direction".into(),
            ));
        }
        let mut out = Vec::new();
        for mask in 0..(1u32 << both.len()) {
            let mut v = spec.clone();
            for (bit, &i) in both.iter().enumerate() {
                let def = plan::edge_type(self.schema, &v.edges[i].edge_type)?;
                let e = &mut v.edges[i];
                e.direction = if mask & (1 << bit) == 0 {
                    Direction::Outgoing
                } else {
                    Direction::Incoming
                };
                // Skip variants the edge's declared endpoints rule out.
                let ty = |a: &str| {
                    spec.nodes
                        .iter()
                        .find(|n| n.alias == a)
                        .map(|n| n.node_type.clone())
                };
                let (s, t) = if e.direction == Direction::Outgoing {
                    (ty(&e.from), ty(&e.to))
                } else {
                    (ty(&e.to), ty(&e.from))
                };
                if let (Some(s), Some(t)) = (s, t)
                    && def.endpoints_known()
                    && !def.connects(&s, &t)
                {
                    v.edges.clear();
                    break;
                }
            }
            if v.edges.len() != spec.edges.len() {
                continue;
            }
            let mut q = match adapter {
                Adapter::Sql => self.sql()?.pattern(&v)?,
                Adapter::Pgq(d) => self.pgq(d)?.pattern(&v)?,
                Adapter::Cypher(d) => self.cypher(d).pattern(&v)?,
            };
            if !both.is_empty() {
                q.notes.push(
                    "Undirected hops run as one statement per direction; the row limit applies to each."
                        .into(),
                );
            }
            out.push(q);
        }
        Ok(out)
    }

    fn target_name(&self) -> String {
        format!("{:?}", self.target.db)
    }

    fn path(&self, spec: &PathSpec) -> Result<Vec<CompiledQuery>, CompileError> {
        if spec.max_hops > MAX_PATH_HOPS {
            return Err(CompileError::TooDeep(MAX_PATH_HOPS));
        }
        if spec.max_hops == 0 || spec.min_hops > spec.max_hops {
            return Err(CompileError::Invalid("the hop range is empty".into()));
        }
        let (from_def, _) = check_identity(self.schema, &spec.from)?;
        let (to_def, _) = check_identity(self.schema, &spec.to)?;
        let a_from = plan::node_adapter(from_def, self.target)?;
        let a_to = plan::node_adapter(to_def, self.target)?;
        if let Adapter::Cypher(d) = a_from {
            if a_to != a_from {
                return Err(CompileError::MixedPattern(self.target_name()));
            }
            for id in &spec.edge_types {
                if plan::edge_adapter(plan::edge_type(self.schema, id)?, self.target)? != a_from {
                    return Err(CompileError::MixedPattern(self.target_name()));
                }
            }
            return Ok(vec![self.cypher(d).path(spec)?]);
        }
        if matches!(a_to, Adapter::Cypher(_)) {
            return Err(CompileError::MixedPattern(self.target_name()));
        }
        // SQL engines: relational, SQL Server native and SQL/PGQ hops can
        // all feed one recursive walk.
        let edges: Vec<&EdgeTypeDef> = if spec.edge_types.is_empty() {
            self.schema
                .edge_types
                .iter()
                .filter(|e| {
                    matches!(
                        plan::edge_adapter(e, self.target),
                        Ok(Adapter::Sql | Adapter::Pgq(_))
                    )
                })
                .collect()
        } else {
            spec.edge_types
                .iter()
                .map(|id| plan::edge_type(self.schema, id))
                .collect::<Result<_, _>>()?
        };
        let dirs = plan::directions(spec.direction);
        // Native fast paths over one node type and one edge type.
        if let [edge] = edges.as_slice()
            && from_def.id == to_def.id
            && spec.shortest
            && spec.direction != Direction::Both
            && spec.min_hops <= 1
        {
            match (&edge.kind, &from_def.source) {
                (EdgeTypeKind::SqlServerEdge { .. }, NodeSource::SqlServerNode { .. })
                    if self.target.caps.sqlserver_shortest_path =>
                {
                    plan::edge_adapter(edge, self.target)?;
                    return Ok(vec![
                        self.sql()?.shortest_path_native(spec, edge, from_def)?,
                    ]);
                }
                (EdgeTypeKind::PgqEdge { .. }, NodeSource::PgqVertex { .. })
                    if self.target.caps.pgq_quantifiers
                        && edge.connects(&from_def.id, &from_def.id) =>
                {
                    if let Adapter::Pgq(d) = plan::edge_adapter(edge, self.target)? {
                        return Ok(vec![
                            self.pgq(d)?.quantified_shortest(spec, edge, from_def)?,
                        ]);
                    }
                }
                _ => {}
            }
        }
        let mut hops = Vec::new();
        let mut pgq = None;
        for edge in &edges {
            match plan::edge_adapter(edge, self.target)? {
                Adapter::Sql => hops.extend(self.sql()?.path_hops(edge, dirs)?),
                Adapter::Pgq(d) => {
                    pgq = Some(d);
                    hops.extend(self.pgq(d)?.path_hops(edge, dirs)?);
                }
                Adapter::Cypher(_) => return Err(CompileError::MixedPattern(self.target_name())),
            }
        }
        let q = match pgq {
            Some(d) => self.pgq(d)?.walk(spec, hops, &edges)?,
            None => super::sql::recursive_walk(
                sql_flavor(self.target)?,
                spec,
                &hops,
                &edges,
                super::flavor::Ctx::default(),
            )?,
        };
        let mut q = q;
        if spec.shortest
            && let [edge] = edges.as_slice()
            && matches!(edge.kind, EdgeTypeKind::SqlServerEdge { .. })
            && !self.target.caps.sqlserver_shortest_path
        {
            q.notes.push(
                "SHORTEST_PATH needs SQL Server 2019 or later; this server gets a bounded recursive search instead."
                    .into(),
            );
        }
        Ok(vec![q])
    }
}
