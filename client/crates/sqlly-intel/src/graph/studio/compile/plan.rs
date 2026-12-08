//! What every adapter shares: which adapter a node or edge type belongs to,
//! how its identity is read, schema validation (G16: no identifier reaches
//! SQL unless the schema has it), predicate rendering, and the path token
//! expressions behind the accumulator format in [`super::rows`].

use super::CompileError;
use super::flavor::{Ctx, Flavor};
use super::rows::path_escape;
use crate::graph::studio::identity::{KeyValue, NodeIdentity};
use crate::graph::studio::ir::{CompareOp, Direction, Predicate};
use crate::graph::studio::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, StudioSchema, TypeId,
};
use crate::graph::studio::target::StudioTarget;
use serde_json::Value;
use sqlly_lang::graph::{GraphDialect, name_eq};

/// Which compiler a type goes through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Adapter {
    /// Ordinary SQL: relational tables and SQL Server node/edge tables.
    Sql,
    /// SQL/PGQ `GRAPH_TABLE` on PostgreSQL 19, Oracle 23ai or DuckPGQ.
    Pgq(GraphDialect),
    /// openCypher on Apache AGE or FalkorDB.
    Cypher(GraphDialect),
}

impl Adapter {
    pub fn describe(self) -> &'static str {
        match self {
            Adapter::Sql => "SQL",
            Adapter::Pgq(d) | Adapter::Cypher(d) => d.display_name(),
        }
    }
}

pub fn pgq_dialect(target: &StudioTarget) -> Result<GraphDialect, CompileError> {
    target
        .caps
        .native
        .iter()
        .copied()
        .find(|d| d.is_sql_pgq())
        .ok_or_else(|| {
            CompileError::Unsupported(
                "SQL/PGQ property graphs".into(),
                "the server has no GRAPH_TABLE support (PostgreSQL 19, Oracle 23ai or DuckDB with duckpgq)"
                    .into(),
            )
        })
}

pub fn cypher_dialect(target: &StudioTarget) -> Result<GraphDialect, CompileError> {
    target
        .caps
        .native
        .iter()
        .copied()
        .find(|d| matches!(d, GraphDialect::PgAge | GraphDialect::FalkorDb))
        .ok_or_else(|| {
            CompileError::Unsupported(
                "Cypher graphs".into(),
                "the server has neither Apache AGE nor FalkorDB".into(),
            )
        })
}

pub fn node_adapter(def: &NodeTypeDef, target: &StudioTarget) -> Result<Adapter, CompileError> {
    Ok(match &def.source {
        NodeSource::Table { .. } | NodeSource::Query { .. } | NodeSource::SqlServerNode { .. } => {
            Adapter::Sql
        }
        NodeSource::PgqVertex { .. } => Adapter::Pgq(pgq_dialect(target)?),
        NodeSource::CypherLabel { .. } => Adapter::Cypher(cypher_dialect(target)?),
    })
}

pub fn edge_adapter(def: &EdgeTypeDef, target: &StudioTarget) -> Result<Adapter, CompileError> {
    Ok(match &def.kind {
        EdgeTypeKind::SqlServerEdge { .. } => {
            if !target.has_native(GraphDialect::SqlServer) {
                return Err(CompileError::Unsupported(
                    format!("edge table `{}`", def.name),
                    "SQL Server graph tables need SQL Server 2017 or later".into(),
                ));
            }
            Adapter::Sql
        }
        EdgeTypeKind::ForeignKey { .. }
        | EdgeTypeKind::Junction { .. }
        | EdgeTypeKind::Join { .. } => Adapter::Sql,
        EdgeTypeKind::PgqEdge { .. } => Adapter::Pgq(pgq_dialect(target)?),
        EdgeTypeKind::CypherRel { .. } => Adapter::Cypher(cypher_dialect(target)?),
    })
}

pub fn sql_flavor(target: &StudioTarget) -> Result<Flavor, CompileError> {
    Flavor::for_db(target.db).ok_or_else(|| {
        CompileError::Unsupported("SQL".into(), "this connection is not a SQL database".into())
    })
}

pub fn node_type<'a>(
    schema: &'a StudioSchema,
    id: &TypeId,
) -> Result<&'a NodeTypeDef, CompileError> {
    schema
        .node_type(id)
        .ok_or_else(|| CompileError::UnknownNodeType(id.0.clone()))
}

pub fn node_type_str<'a>(
    schema: &'a StudioSchema,
    id: &str,
) -> Result<&'a NodeTypeDef, CompileError> {
    node_type(schema, &TypeId(id.to_string()))
}

pub fn edge_type<'a>(
    schema: &'a StudioSchema,
    id: &TypeId,
) -> Result<&'a EdgeTypeDef, CompileError> {
    schema
        .edge_type(id)
        .ok_or_else(|| CompileError::UnknownEdgeType(id.0.clone()))
}

/// The schema's own spelling of a property, or an error (G16).
pub fn property<'a>(
    type_id: &TypeId,
    props: &'a [PropertyInfo],
    name: &str,
) -> Result<&'a PropertyInfo, CompileError> {
    props
        .iter()
        .find(|p| p.name == name)
        .or_else(|| props.iter().find(|p| name_eq(&p.name, name)))
        .ok_or_else(|| CompileError::UnknownProperty {
            type_id: type_id.0.clone(),
            property: name.to_string(),
        })
}

/// How a node type's identity is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ident {
    /// Key columns, in key order.
    Columns(Vec<String>),
    /// SQL Server `$node_id` / `$edge_id` through `GRAPH_ID_FROM_*_ID`.
    SqlServerGraphId,
    /// Cypher `id(x)`.
    CypherId,
}

impl Ident {
    pub fn is_opaque(&self) -> bool {
        !matches!(self, Ident::Columns(_))
    }

    pub fn arity(&self) -> usize {
        match self {
            Ident::Columns(c) => c.len(),
            _ => 1,
        }
    }
}

pub fn node_ident(def: &NodeTypeDef) -> Result<Ident, CompileError> {
    match &def.source {
        NodeSource::CypherLabel { .. } => Ok(Ident::CypherId),
        NodeSource::SqlServerNode { .. } if def.key.is_empty() => Ok(Ident::SqlServerGraphId),
        _ if def.key.is_empty() => Err(CompileError::NoStableKey(def.id.0.clone())),
        _ => {
            // Key columns must be real columns of the type (G16).
            for k in &def.key {
                property(&def.id, &def.properties, k)?;
            }
            Ok(Ident::Columns(def.key.clone()))
        }
    }
}

pub fn edge_ident(def: &EdgeTypeDef) -> Ident {
    match &def.kind {
        EdgeTypeKind::SqlServerEdge { .. } if def.key.is_empty() => Ident::SqlServerGraphId,
        EdgeTypeKind::CypherRel { .. } => Ident::CypherId,
        EdgeTypeKind::Junction { row_key, .. } => Ident::Columns(row_key.clone()),
        EdgeTypeKind::ForeignKey { .. } | EdgeTypeKind::Join { .. } => Ident::Columns(Vec::new()),
        _ => Ident::Columns(def.key.clone()),
    }
}

pub fn edge_is_virtual(def: &EdgeTypeDef) -> bool {
    !def.kind.is_native()
}

/// Check a node identity against its type: same database scope is the
/// caller's job; here the type exists and the key has the right arity.
pub fn check_identity<'a>(
    schema: &'a StudioSchema,
    id: &NodeIdentity,
) -> Result<(&'a NodeTypeDef, Ident), CompileError> {
    let def = node_type_str(schema, &id.type_id)?;
    let ident = node_ident(def)?;
    if ident.arity() != id.key.len() {
        return Err(CompileError::KeyArity {
            type_id: id.type_id.clone(),
            expected: ident.arity(),
            got: id.key.len(),
        });
    }
    if !ident.is_opaque() && id.key.iter().any(|k| matches!(k, KeyValue::Opaque(_))) {
        return Err(CompileError::Invalid(format!(
            "`{}` is addressed by its key columns, not an engine id",
            id.display()
        )));
    }
    Ok((def, ident))
}

/// Non-wide properties (the light set loaded with every node), or all.
pub fn shown_properties(props: &[PropertyInfo], wide: bool) -> Vec<&PropertyInfo> {
    props.iter().filter(|p| wide || !p.wide).collect()
}

/// Declared endpoint pairs where `node` is the source (`outgoing`) or the
/// target. Unconstrained edges allow anything (`None`).
pub fn neighbour_types(edge: &EdgeTypeDef, node: &TypeId, outgoing: bool) -> Option<Vec<TypeId>> {
    if !edge.endpoints_known() {
        return None;
    }
    let mut out: Vec<TypeId> = Vec::new();
    for (s, t) in &edge.endpoints {
        let (here, there) = if outgoing { (s, t) } else { (t, s) };
        if here == node && !out.contains(there) {
            out.push(there.clone());
        }
    }
    Some(out)
}

pub fn directions(d: Direction) -> &'static [bool] {
    match d {
        Direction::Outgoing => &[true],
        Direction::Incoming => &[false],
        Direction::Both => &[true, false],
    }
}

// ---- predicates ---------------------------------------------------------

/// How one adapter spells a predicate.
pub trait PredicateSyntax {
    /// The expression for `alias.property` (already validated and quoted).
    fn property(
        &self,
        alias: &str,
        property: &str,
    ) -> Result<(String, Option<String>), CompileError>;
    fn literal(
        &self,
        ctx: &mut Ctx,
        value: &Value,
        sql_type: Option<&str>,
    ) -> Result<String, CompileError>;
    /// `expr` case-insensitively starts with / contains `text`.
    fn like(
        &self,
        ctx: &mut Ctx,
        expr: &str,
        text: &str,
        contains: bool,
    ) -> Result<String, CompileError>;
}

pub fn render_predicate(
    p: &Predicate,
    syntax: &dyn PredicateSyntax,
    ctx: &mut Ctx,
) -> Result<String, CompileError> {
    Ok(match p {
        Predicate::Compare {
            alias,
            property,
            op,
            value,
        } => {
            let (expr, sql_type) = syntax.property(alias, property)?;
            let sql_type = sql_type.as_deref();
            match op {
                CompareOp::IsNull => format!("{expr} IS NULL"),
                CompareOp::IsNotNull => format!("{expr} IS NOT NULL"),
                CompareOp::Eq if value.is_null() => format!("{expr} IS NULL"),
                CompareOp::NotEq if value.is_null() => format!("{expr} IS NOT NULL"),
                CompareOp::StartsWith | CompareOp::Contains => {
                    let text = match value {
                        Value::String(s) => s.clone(),
                        Value::Number(n) => n.to_string(),
                        _ => {
                            return Err(CompileError::Invalid(
                                "a text match needs a text value".into(),
                            ));
                        }
                    };
                    let contains = *op == CompareOp::Contains;
                    if contains {
                        ctx.note("A “contains” filter cannot use an index and scans the column.");
                    }
                    syntax.like(ctx, &expr, &text, contains)?
                }
                _ => {
                    let sym = match op {
                        CompareOp::Eq => "=",
                        CompareOp::NotEq => "<>",
                        CompareOp::Lt => "<",
                        CompareOp::LtEq => "<=",
                        CompareOp::Gt => ">",
                        _ => ">=",
                    };
                    let lit = syntax.literal(ctx, value, sql_type)?;
                    format!("{expr} {sym} {lit}")
                }
            }
        }
        Predicate::And(ps) | Predicate::Or(ps) => {
            let joiner = if matches!(p, Predicate::And(_)) {
                " AND "
            } else {
                " OR "
            };
            if ps.is_empty() {
                return Ok(if matches!(p, Predicate::And(_)) {
                    "1 = 1"
                } else {
                    "1 = 0"
                }
                .into());
            }
            let parts: Result<Vec<String>, CompileError> = ps
                .iter()
                .map(|q| render_predicate(q, syntax, ctx).map(|s| format!("({s})")))
                .collect();
            // Parenthesised as a whole: callers AND it with other conditions.
            format!("({})", parts?.join(joiner))
        }
        Predicate::Not(q) => format!("NOT ({})", render_predicate(q, syntax, ctx)?),
    })
}

// ---- path tokens --------------------------------------------------------

/// The accumulator tag for a key column: `i` where the driver hands back
/// an integer cell, `o` for booleans, `s` otherwise (see [`super::rows`]).
pub fn key_tag(prop: Option<&PropertyInfo>) -> char {
    let Some(t) = prop.and_then(|p| p.data_type.as_deref()) else {
        return 's';
    };
    let t = t.to_ascii_lowercase();
    let base = t.split(['(', ' ']).next().unwrap_or("");
    match base {
        "int" | "integer" | "bigint" | "smallint" | "tinyint" | "mediumint" | "int2" | "int4"
        | "int8" | "serial" | "bigserial" | "smallserial" | "serial4" | "serial8" | "int16"
        | "int32" | "int64" | "uint8" | "uint16" | "uint32" | "uint64" | "utinyint"
        | "usmallint" | "uinteger" | "ubigint" | "long" | "short" => 'i',
        // Oracle hands integral NUMBERs back as integers.
        "number" => 'i',
        "bit" | "bool" | "boolean" => 'o',
        _ => 's',
    }
}

/// `'<escaped type>='` as text the caller turns into a literal.
pub fn node_token_prefix(type_id: &str) -> String {
    format!("{}=", path_escape(type_id))
}

pub fn edge_token_prefix(type_id: &str, reversed: bool) -> String {
    format!(
        "{}{}=",
        if reversed { '<' } else { '>' },
        path_escape(type_id)
    )
}

/// SQL for one key component's value as accumulator text, with `%`, `;`
/// and `|` percent-escaped for text keys.
pub fn sql_key_component(flavor: Flavor, expr: &str, tag: char) -> String {
    let text = flavor.cast_text(expr);
    if tag == 's' {
        let rep = |e: String, from: &str, to: &str| {
            format!(
                "REPLACE({e}, {}, {})",
                flavor.string_literal(from),
                flavor.string_literal(to)
            )
        };
        rep(rep(rep(text, "%", "%25"), ";", "%3B"), "|", "%7C")
    } else {
        text
    }
}

/// SQL for a whole token: literal prefix then the components joined by `|`.
pub fn sql_token(flavor: Flavor, prefix: &str, comps: &[(String, char)]) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut literal = prefix.to_string();
    for (i, (expr, tag)) in comps.iter().enumerate() {
        if i > 0 {
            literal.push('|');
        }
        literal.push_str(&format!("{tag}:"));
        parts.push(flavor.string_literal(&literal));
        parts.push(sql_key_component(flavor, expr, *tag));
        literal.clear();
    }
    if !literal.is_empty() {
        parts.push(flavor.string_literal(&literal));
    }
    if parts.len() == 1 {
        return parts.remove(0);
    }
    flavor.concat(&parts)
}

/// The token of a known node, rendered in Rust (anchors, targets).
pub fn literal_token(type_id: &str, key: &[KeyValue]) -> String {
    let comps: Vec<String> = key
        .iter()
        .map(|k| {
            let (tag, text) = match k {
                KeyValue::Int(i) => ('i', i.to_string()),
                KeyValue::Bool(b) => ('o', if *b { "1".into() } else { "0".into() }),
                KeyValue::Opaque(s) => ('x', s.clone()),
                KeyValue::Decimal(s) => ('i', s.clone()),
                KeyValue::Text(s)
                | KeyValue::Uuid(s)
                | KeyValue::Temporal(s)
                | KeyValue::Bytes(s) => ('s', s.clone()),
            };
            let escaped: String = text
                .replace('%', "%25")
                .replace(';', "%3B")
                .replace('|', "%7C");
            format!("{tag}:{escaped}")
        })
        .collect();
    format!("{}{}", node_token_prefix(type_id), comps.join("|"))
}

/// A neighbour-count request (on demand only, §8).
pub struct CountSpec<'a> {
    pub node: &'a NodeIdentity,
    pub direction: Direction,
}

/// A SQL Server graph id from an opaque key.
pub fn opaque_graph_id(key: &[KeyValue]) -> Result<i64, CompileError> {
    match key {
        [k] => super::flavor::opaque_int(k),
        _ => Err(CompileError::Invalid("a graph id is one value".into())),
    }
}

pub fn check_key_arity(
    def: &NodeTypeDef,
    ident: &Ident,
    key: &[KeyValue],
) -> Result<(), CompileError> {
    if ident.arity() != key.len() {
        return Err(CompileError::KeyArity {
            type_id: def.id.0.clone(),
            expected: ident.arity(),
            got: key.len(),
        });
    }
    Ok(())
}

/// A directed pattern edge's (stored source alias, stored target alias).
/// `Both` is expanded into directed variants before compiling.
pub fn stored_ends(
    e: &crate::graph::studio::ir::PatternEdge,
) -> Result<(&str, &str), CompileError> {
    match e.direction {
        Direction::Outgoing => Ok((&e.from, &e.to)),
        Direction::Incoming => Ok((&e.to, &e.from)),
        Direction::Both => Err(CompileError::Invalid(
            "an undirected pattern hop reached the compiler unexpanded".into(),
        )),
    }
}
