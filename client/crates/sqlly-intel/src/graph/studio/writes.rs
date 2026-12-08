//! Controlled editing (spec §13): staged node/edge creates, property
//! updates and deletes compiled to reviewed DML per target, with
//! exactly-one endpoint resolution for SQL Server edge inserts, optimistic
//! concurrency, dependent-edge review before node deletes and a read-only
//! gate (G25-G28). Never executes anything itself. Owned by slice S2.
//!
//! A [`WritePlan`] is what the review dialog shows and what the executor
//! runs, in order, inside the plan's transaction:
//!
//! 1. `transaction.begin` (when the engine has one);
//! 2. every [`PlannedStatement`]; after each, the executor compares the
//!    affected-row count or returned-row count with `expect`, and on a
//!    mismatch runs `transaction.rollback` and reports `mismatch` (a stale
//!    rowversion surfaces as [`Mismatch::Conflict`], never as a silent
//!    overwrite, G26);
//! 3. `transaction.commit`.
//!
//! Server errors (constraint violations, permissions) also roll back; they
//! are explained with [`explain_write_error`] (G27). Server constraints and
//! permissions stay authoritative: the plan never disables them.
//!
//! Identifiers come from the [`StudioSchema`] and are always quoted; values
//! are escaped literals ([`super::sqltext`]). Nothing here cascades: a node
//! delete first needs a review of its dependent edges, then removes exactly
//! the confirmed ones and checks that none are left before deleting the
//! node (G28).

use super::identity::{EdgeIdentity, KeyValue, NodeIdentity};
use super::schema::{EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, StudioSchema, TypeId};
use super::sqltext::{
    cypher_ident, cypher_key, cypher_value, key_literal, qualified, quote_ident, quote_table,
    value_literal,
};
use super::target::StudioTarget;
use crate::graph::engines::{falkordb::graph_query, pg_age::cypher_call};
use crate::graph::sqlgen::limit_clauses;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlly_lang::graph::{GraphDialect, TableRef, name_eq};
use sqlly_lang::sqlmodel::Dialect;

/// Rows a dependent-edge review fetches per edge type (one more is asked
/// for so truncation shows).
pub const REVIEW_LIMIT: u32 = 1_000;

/// How an update proves the row is unchanged since it was read.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConcurrencyCheck {
    /// SQL Server `rowversion` / `timestamp` column, value as hex.
    RowVersion { column: String, value: String },
    /// PostgreSQL `xmin` as read with the row.
    Xmin(String),
    /// Oracle `ORA_ROWSCN` as read with the row.
    OraRowscn(String),
    /// Compare these columns with the values originally read (NULL-safe).
    /// Must include every column being changed; wide columns cannot be
    /// compared.
    OriginalValues(Vec<(String, Value)>),
}

/// One dependent edge of a node about to be deleted, as listed by a
/// [`ReviewQuery`]. `key` is the referencing row's key (FK), the junction
/// row key, or the native edge id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DependentEdge {
    pub edge_type: TypeId,
    pub key: Vec<KeyValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeleteConfirmation {
    /// The dependents have not been reviewed yet: planning returns the
    /// review queries instead of a plan.
    NotReviewed,
    /// The user reviewed the listed dependents and confirmed removing
    /// exactly these. Anything else found at execution rolls back.
    Confirmed(Vec<DependentEdge>),
}

/// One staged edit. A review holds a handful, so variant size does not
/// matter more than plain fields do.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StagedChange {
    CreateNode {
        type_id: TypeId,
        values: Vec<(String, Value)>,
    },
    UpdateProperties {
        node: NodeIdentity,
        changes: Vec<(String, Value)>,
        check: ConcurrencyCheck,
    },
    DeleteNode {
        node: NodeIdentity,
        dependents: DeleteConfirmation,
    },
    CreateEdge {
        edge_type: TypeId,
        source: NodeIdentity,
        target: NodeIdentity,
        properties: Vec<(String, Value)>,
    },
    DeleteEdge {
        edge: EdgeIdentity,
    },
    /// Move an edge to new endpoints. Not a property update: FK edges
    /// become an explicit FK column update, junction rows an update of
    /// their endpoint columns, native edges a delete + insert (the edge id
    /// changes; `properties` are written to the new edge).
    ChangeEdgeEndpoint {
        edge: EdgeIdentity,
        source: NodeIdentity,
        target: NodeIdentity,
        properties: Vec<(String, Value)>,
    },
}

/// What the executor checks after a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expect {
    /// Rows affected by DML.
    AffectedRows(u64),
    /// Rows returned by a query (pre-checks, guards, Cypher `RETURN`).
    ResultRows(u64),
}

/// Why a statement's count did not match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mismatch {
    /// The row changed or was linked since it was read (optimistic
    /// concurrency).
    Conflict,
    /// Not exactly one source and one target resolved.
    EndpointNotResolved,
    /// The row or edge no longer exists.
    NotFound,
    /// The node has dependent edges that were not confirmed.
    UnconfirmedDependents,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedStatement {
    /// Exactly what is sent (no trailing `;`).
    pub sql: String,
    pub expect: Expect,
    pub on_mismatch: Mismatch,
    /// Shown when the check fails.
    pub mismatch_message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    pub begin: Option<String>,
    pub commit: Option<String>,
    pub rollback: Option<String>,
    /// All statements commit or roll back together. FalkorDB runs each
    /// query on its own, so a failed check there stops the plan but leaves
    /// earlier statements applied (pre-checks run first to make that rare).
    pub atomic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WritePlan {
    pub transaction: Transaction,
    pub statements: Vec<PlannedStatement>,
    /// One line per staged change, for the review dialog.
    pub summary: Vec<String>,
    pub notes: Vec<String>,
}

impl WritePlan {
    /// The whole plan as one script, for the preview pane and "copy SQL".
    pub fn script(&self) -> String {
        let mut out = Vec::new();
        out.extend(self.transaction.begin.clone());
        out.extend(self.statements.iter().map(|s| s.sql.clone()));
        out.extend(self.transaction.commit.clone());
        out.iter().map(|s| format!("{s};\n")).collect()
    }
}

/// A bounded query listing one edge type's dependents of a node (G28).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewQuery {
    pub edge_type: TypeId,
    pub sql: String,
    /// Result columns holding each dependent's key, in order.
    pub key_columns: Vec<String>,
    pub description: String,
    pub limit: u32,
}

/// Rows of a [`ReviewQuery`] as dependents.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DependentList {
    pub edges: Vec<DependentEdge>,
    /// More than `limit` dependents exist; the list cannot be confirmed as
    /// complete.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error, Serialize, Deserialize)]
pub enum WriteError {
    #[error("{0}")]
    ReadOnly(String),
    #[error("unknown node type `{0}`")]
    UnknownNodeType(String),
    #[error("unknown edge type `{0}`")]
    UnknownEdgeType(String),
    #[error("`{property}` is not a property of `{type_id}`")]
    UnknownProperty { type_id: String, property: String },
    #[error("`{0}` cannot be edited: {1}")]
    NotEditable(String, String),
    #[error("{0}")]
    ReadOnlyEdge(String),
    #[error("`{edge}` cannot connect `{from}` to `{to}`")]
    InvalidEndpoints {
        edge: String,
        from: String,
        to: String,
    },
    #[error("the key has {got} values but `{type_id}` has {expected} key columns")]
    KeyArity {
        type_id: String,
        expected: usize,
        got: usize,
    },
    #[error("review the dependent relationships of {node} before deleting it")]
    DependentReviewRequired {
        node: String,
        queries: Vec<ReviewQuery>,
    },
    #[error("{0}")]
    DependentBlocksDelete(String),
    #[error("{0} is not supported here: {1}")]
    Unsupported(String, String),
    #[error("{0}")]
    Invalid(String),
}

/// A short explanation of a server error raised by a write, for the review
/// dialog (G27). The server's own message is always shown too.
pub fn explain_write_error(message: &str) -> String {
    let m = message.to_ascii_lowercase();
    let says = |needles: &[&str]| needles.iter().any(|n| m.contains(n));
    if says(&["edge constraint"]) {
        "The edge table's constraint does not allow this pair of node types, or a node it \
         references still has edges. Nothing was changed."
    } else if says(&[
        "foreign key constraint",
        "violates foreign key",
        "a foreign key constraint fails",
        "ora-02291",
        "ora-02292",
        "foreign key mismatch",
    ]) {
        "A foreign key rejected the change: the referenced row is missing, or other rows still \
         reference this one. Nothing was changed."
    } else if says(&[
        "unique constraint",
        "duplicate key",
        "duplicate entry",
        "ora-00001",
        "unique index",
    ]) {
        "A row with the same key or unique value already exists. Nothing was changed."
    } else if says(&["not null", "cannot insert the value null", "ora-01400"]) {
        "A required column has no value. Nothing was changed."
    } else if says(&[
        "permission",
        "denied",
        "insufficient privileges",
        "ora-01031",
    ]) {
        "The server refused the change for this login. Nothing was changed."
    } else if says(&["deadlock", "lock timeout", "could not serialize"]) {
        "Another session held the rows; try again. Nothing was changed."
    } else {
        "The server rejected the change and the transaction was rolled back."
    }
    .to_string()
}

/// Turn review rows into dependents. Rows with a NULL key component are
/// skipped.
pub fn dependents_from_rows(
    review: &ReviewQuery,
    columns: &[String],
    rows: &[Vec<Value>],
) -> DependentList {
    let idx: Vec<Option<usize>> = review
        .key_columns
        .iter()
        .map(|k| columns.iter().position(|c| name_eq(c, k)))
        .collect();
    let mut out = DependentList {
        truncated: rows.len() > review.limit as usize,
        ..DependentList::default()
    };
    for row in rows.iter().take(review.limit as usize) {
        let key: Option<Vec<KeyValue>> = idx
            .iter()
            .map(|i| i.and_then(|i| row.get(i)).and_then(KeyValue::from_json))
            .collect();
        if let Some(key) = key {
            out.edges.push(DependentEdge {
                edge_type: review.edge_type.clone(),
                key,
            });
        }
    }
    out
}

/// Plan staged changes for `target`. Refuses everything when the
/// connection is read-only (G25).
pub fn plan_writes(
    changes: &[StagedChange],
    schema: &StudioSchema,
    target: &StudioTarget,
    read_only: bool,
) -> Result<WritePlan, WriteError> {
    if read_only {
        return Err(WriteError::ReadOnly(
            "this connection is read-only; nothing was sent".into(),
        ));
    }
    if !target.caps.writes_enabled {
        return Err(WriteError::ReadOnly(
            "write mode is off for this connection; turn it on to stage changes".into(),
        ));
    }
    if changes.is_empty() {
        return Err(WriteError::Invalid("there are no staged changes".into()));
    }
    let mut p = Planner {
        schema,
        dialect: target.family(),
        falkor: target.has_native(GraphDialect::FalkorDb)
            && !target.has_native(GraphDialect::PgAge),
        statements: Vec::new(),
        summary: Vec::new(),
        notes: Vec::new(),
    };
    for c in changes {
        p.change(c)?;
    }
    let transaction = if p.falkor {
        p.notes.push(
            "FalkorDB runs each statement on its own: a failed check stops the plan, but \
             statements before it stay applied."
                .into(),
        );
        Transaction {
            begin: None,
            commit: None,
            rollback: None,
            atomic: false,
        }
    } else {
        transaction_for(p.dialect)
    };
    Ok(WritePlan {
        transaction,
        statements: p.statements,
        summary: p.summary,
        notes: p.notes,
    })
}

fn transaction_for(d: Dialect) -> Transaction {
    let t = |b: Option<&str>, c: &str, r: &str| Transaction {
        begin: b.map(str::to_string),
        commit: Some(c.to_string()),
        rollback: Some(r.to_string()),
        atomic: true,
    };
    match d {
        Dialect::SqlServer => t(
            Some("SET XACT_ABORT ON; BEGIN TRANSACTION"),
            "COMMIT TRANSACTION",
            "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION",
        ),
        Dialect::MySql => t(Some("START TRANSACTION"), "COMMIT", "ROLLBACK"),
        // Oracle opens a transaction implicitly with the first DML.
        Dialect::Oracle => t(None, "COMMIT", "ROLLBACK"),
        Dialect::Postgres | Dialect::Sqlite => t(Some("BEGIN"), "COMMIT", "ROLLBACK"),
    }
}

/// Where a node type's rows are written.
enum NodeStore<'a> {
    Sql {
        table: &'a TableRef,
        /// SQL Server `AS NODE` table (has `$node_id`).
        native: bool,
    },
    Cypher {
        graph: &'a str,
        label: &'a str,
    },
}

struct Planner<'a> {
    schema: &'a StudioSchema,
    dialect: Dialect,
    falkor: bool,
    statements: Vec<PlannedStatement>,
    summary: Vec<String>,
    notes: Vec<String>,
}

fn stmt(
    sql: String,
    expect: Expect,
    on_mismatch: Mismatch,
    msg: impl Into<String>,
) -> PlannedStatement {
    PlannedStatement {
        sql,
        expect,
        on_mismatch,
        mismatch_message: msg.into(),
    }
}

impl<'a> Planner<'a> {
    fn q(&self, name: &str) -> String {
        quote_ident(self.dialect, name)
    }

    fn table(&self, t: &TableRef) -> String {
        quote_table(self.dialect, t)
    }

    fn lit(&self, v: &Value) -> String {
        value_literal(self.dialect, v)
    }

    fn node_type(&self, id: &str) -> Result<&'a NodeTypeDef, WriteError> {
        if id.starts_with("map:") {
            return Err(WriteError::NotEditable(
                id.to_string(),
                "nodes from a result mapping are read-only".into(),
            ));
        }
        self.schema
            .node_type(&TypeId::new(id))
            .ok_or_else(|| WriteError::UnknownNodeType(id.to_string()))
    }

    fn edge_type(&self, id: &str) -> Result<&'a EdgeTypeDef, WriteError> {
        self.schema
            .edge_type(&TypeId::new(id))
            .ok_or_else(|| WriteError::UnknownEdgeType(id.to_string()))
    }

    fn store(&self, n: &'a NodeTypeDef) -> Result<NodeStore<'a>, WriteError> {
        let s = match &n.source {
            NodeSource::Table { table } | NodeSource::PgqVertex { table, .. } => NodeStore::Sql {
                table,
                native: false,
            },
            NodeSource::SqlServerNode { table } => NodeStore::Sql {
                table,
                native: true,
            },
            NodeSource::CypherLabel { graph, label } => NodeStore::Cypher { graph, label },
            NodeSource::Query { .. } => {
                return Err(WriteError::NotEditable(
                    n.name.clone(),
                    "it is a configured query".into(),
                ));
            }
        };
        let cypher = matches!(s, NodeStore::Cypher { .. });
        if self.falkor && !cypher {
            return Err(WriteError::Unsupported(
                format!("writing `{}`", n.name),
                "a FalkorDB connection only holds graph labels".into(),
            ));
        }
        Ok(s)
    }

    /// The type must be editable: a base table/label with a stable key.
    fn editable(&self, n: &'a NodeTypeDef) -> Result<NodeStore<'a>, WriteError> {
        let store = self.store(n)?;
        let native_id = matches!(
            store,
            NodeStore::Cypher { .. } | NodeStore::Sql { native: true, .. }
        );
        if !n.editable && !(native_id && n.key.is_empty()) {
            return Err(WriteError::NotEditable(
                n.name.clone(),
                if n.key.is_empty() {
                    "it has no primary or unique key".into()
                } else {
                    "it is a view or read-only projection".into()
                },
            ));
        }
        Ok(store)
    }

    fn property(&self, n: &NodeTypeDef, name: &str) -> Result<String, WriteError> {
        n.property(name)
            .map(|p| p.name.clone())
            .ok_or_else(|| WriteError::UnknownProperty {
                type_id: n.id.to_string(),
                property: name.to_string(),
            })
    }

    fn check_key(&self, n: &NodeTypeDef, id: &NodeIdentity) -> Result<(), WriteError> {
        if id.type_id != n.id.as_str() {
            return Err(WriteError::Invalid(format!(
                "{} is not a {}",
                id.display(),
                n.name
            )));
        }
        let opaque = matches!(id.key.as_slice(), [KeyValue::Opaque(_)]);
        if n.key.is_empty() && !opaque {
            return Err(WriteError::NotEditable(
                n.name.clone(),
                "it has no primary or unique key".into(),
            ));
        }
        if !n.key.is_empty() && !opaque && id.key.len() != n.key.len() {
            return Err(WriteError::KeyArity {
                type_id: n.id.to_string(),
                expected: n.key.len(),
                got: id.key.len(),
            });
        }
        Ok(())
    }

    /// `[alias.]key = literal AND ...` for one SQL row.
    fn sql_key_where(
        &self,
        n: &NodeTypeDef,
        id: &NodeIdentity,
        alias: Option<&str>,
    ) -> Result<String, WriteError> {
        Ok(self.sql_key_parts(n, id, alias)?.join(" AND "))
    }

    fn sql_key_parts(
        &self,
        n: &NodeTypeDef,
        id: &NodeIdentity,
        alias: Option<&str>,
    ) -> Result<Vec<String>, WriteError> {
        self.check_key(n, id)?;
        let col = |c: &str| match alias {
            Some(a) => qualified(self.dialect, a, c),
            None => self.q(c),
        };
        if let [KeyValue::Opaque(nid)] = id.key.as_slice() {
            let NodeSource::SqlServerNode { .. } = n.source else {
                return Err(WriteError::Invalid(format!(
                    "{} has an engine id but {} is not a native node table",
                    id.display(),
                    n.name
                )));
            };
            let pseudo = match alias {
                Some(a) => format!("{}.$node_id", self.q(a)),
                None => "$node_id".into(),
            };
            return Ok(vec![format!(
                "{pseudo} = {}",
                self.lit(&Value::String(nid.clone()))
            )]);
        }
        Ok(n.key
            .iter()
            .zip(&id.key)
            .map(|(c, k)| format!("{} = {}", col(c), key_literal(self.dialect, k)))
            .collect())
    }

    /// `n.key = v AND ...` / `id(n) = X` for one Cypher node.
    fn cypher_key_where(
        &self,
        n: &NodeTypeDef,
        id: &NodeIdentity,
        var: &str,
    ) -> Result<String, WriteError> {
        self.check_key(n, id)?;
        if let [KeyValue::Opaque(_)] = id.key.as_slice() {
            return Ok(format!("id({var}) = {}", cypher_key(&id.key[0])));
        }
        Ok(n.key
            .iter()
            .zip(&id.key)
            .map(|(c, k)| format!("{var}.{} = {}", cypher_ident(c), cypher_key(k)))
            .collect::<Vec<_>>()
            .join(" AND "))
    }

    fn dual(&self) -> &'static str {
        match self.dialect {
            Dialect::Oracle | Dialect::MySql => " FROM DUAL",
            _ => "",
        }
    }

    /// `SELECT 1 WHERE (count of each row) = 1 AND ...`: one row back means
    /// every endpoint resolves to exactly one row.
    fn exactly_one(
        &self,
        rows: &[(&NodeTypeDef, &NodeIdentity)],
    ) -> Result<PlannedStatement, WriteError> {
        let mut conds = Vec::new();
        for (n, id) in rows {
            let NodeStore::Sql { table, .. } = self.store(n)? else {
                return Err(WriteError::Invalid(format!(
                    "{} is a graph label, not a table row",
                    id.display()
                )));
            };
            conds.push(format!(
                "(SELECT COUNT(*) FROM {} WHERE {}) = 1",
                self.table(table),
                self.sql_key_where(n, id, None)?
            ));
        }
        let names: Vec<String> = rows.iter().map(|(_, id)| id.display()).collect();
        Ok(stmt(
            format!(
                "SELECT 1 AS {}{} WHERE {}",
                self.q("ok"),
                self.dual(),
                conds.join(" AND ")
            ),
            Expect::ResultRows(1),
            Mismatch::EndpointNotResolved,
            format!("{} must each match exactly one row", names.join(" and ")),
        ))
    }

    fn cypher(&self, graph: &str, body: String) -> String {
        if self.falkor {
            graph_query(graph, &body)
        } else {
            cypher_call(graph, &body, &["v"])
        }
    }

    fn change(&mut self, c: &StagedChange) -> Result<(), WriteError> {
        match c {
            StagedChange::CreateNode { type_id, values } => self.create_node(type_id, values),
            StagedChange::UpdateProperties {
                node,
                changes,
                check,
            } => self.update(node, changes, check),
            StagedChange::DeleteNode { node, dependents } => self.delete_node(node, dependents),
            StagedChange::CreateEdge {
                edge_type,
                source,
                target,
                properties,
            } => {
                let e = self.edge_type(edge_type.as_str())?;
                self.create_edge(e, source, target, properties)
            }
            StagedChange::DeleteEdge { edge } => self.delete_edge(edge),
            StagedChange::ChangeEdgeEndpoint {
                edge,
                source,
                target,
                properties,
            } => self.change_endpoint(edge, source, target, properties),
        }
    }

    fn create_node(
        &mut self,
        type_id: &TypeId,
        values: &[(String, Value)],
    ) -> Result<(), WriteError> {
        let n = self.node_type(type_id.as_str())?;
        let store = self.editable(n)?;
        if values.is_empty() {
            return Err(WriteError::Invalid(format!(
                "a new {} needs values",
                n.name
            )));
        }
        match store {
            NodeStore::Sql { table, .. } => {
                let mut cols = Vec::new();
                let mut lits = Vec::new();
                for (c, v) in values {
                    cols.push(self.q(&self.property(n, c)?));
                    lits.push(self.lit(v));
                }
                self.statements.push(stmt(
                    format!(
                        "INSERT INTO {} ({}) VALUES ({})",
                        self.table(table),
                        cols.join(", "),
                        lits.join(", ")
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::NotFound,
                    format!("the new {} was not inserted", n.name),
                ));
            }
            NodeStore::Cypher { graph, label } => {
                let props = cypher_props(values);
                self.statements.push(stmt(
                    self.cypher(
                        graph,
                        format!("CREATE (n:{} {props}) RETURN id(n)", cypher_ident(label)),
                    ),
                    Expect::ResultRows(1),
                    Mismatch::NotFound,
                    format!("the new {} was not created", n.name),
                ));
            }
        }
        let shown: Vec<String> = values
            .iter()
            .map(|(c, v)| format!("{c} = {}", short(v)))
            .collect();
        self.summary
            .push(format!("Create {} ({})", n.name, shown.join(", ")));
        Ok(())
    }

    fn update(
        &mut self,
        id: &NodeIdentity,
        changes: &[(String, Value)],
        check: &ConcurrencyCheck,
    ) -> Result<(), WriteError> {
        let n = self.node_type(&id.type_id)?;
        let store = self.editable(n)?;
        if changes.is_empty() {
            return Err(WriteError::Invalid(format!(
                "nothing to change on {}",
                id.display()
            )));
        }
        let mut changed = Vec::new();
        for (c, v) in changes {
            let name = self.property(n, c)?;
            if n.key.iter().any(|k| name_eq(k, &name)) {
                return Err(WriteError::NotEditable(
                    format!("{}.{name}", n.name),
                    "key columns identify the node; create a new node instead".into(),
                ));
            }
            changed.push((name, v));
        }
        let conflict = format!(
            "{} changed or was deleted since it was read; reload it and review the edit",
            id.display()
        );
        match store {
            NodeStore::Sql { table, .. } => {
                let sets: Vec<String> = changed
                    .iter()
                    .map(|(c, v)| format!("{} = {}", self.q(c), self.lit(v)))
                    .collect();
                let guard = self.sql_concurrency(n, &changed, check)?;
                self.statements.push(stmt(
                    format!(
                        "UPDATE {} SET {} WHERE {} AND {guard}",
                        self.table(table),
                        sets.join(", "),
                        self.sql_key_where(n, id, None)?
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::Conflict,
                    conflict,
                ));
            }
            NodeStore::Cypher { graph, label } => {
                let ConcurrencyCheck::OriginalValues(orig) = check else {
                    return Err(WriteError::Unsupported(
                        "row versions".into(),
                        "graph labels are checked against their original values".into(),
                    ));
                };
                self.require_changed_columns(&changed, orig)?;
                let mut conds = vec![self.cypher_key_where(n, id, "n")?];
                for (c, v) in orig {
                    conds.push(match v {
                        Value::Null => format!("n.{} IS NULL", cypher_ident(c)),
                        v => format!("n.{} = {}", cypher_ident(c), cypher_value(v)),
                    });
                }
                let sets: Vec<String> = changed
                    .iter()
                    .map(|(c, v)| format!("n.{} = {}", cypher_ident(c), cypher_value(v)))
                    .collect();
                self.statements.push(stmt(
                    self.cypher(
                        graph,
                        format!(
                            "MATCH (n:{}) WHERE {} SET {} RETURN id(n)",
                            cypher_ident(label),
                            conds.join(" AND "),
                            sets.join(", ")
                        ),
                    ),
                    Expect::ResultRows(1),
                    Mismatch::Conflict,
                    conflict,
                ));
            }
        }
        let names: Vec<&str> = changed.iter().map(|(c, _)| c.as_str()).collect();
        self.summary
            .push(format!("Update {}: {}", id.display(), names.join(", ")));
        Ok(())
    }

    fn require_changed_columns(
        &self,
        changed: &[(String, &Value)],
        orig: &[(String, Value)],
    ) -> Result<(), WriteError> {
        for (c, _) in changed {
            if !orig.iter().any(|(o, _)| name_eq(o, c)) {
                return Err(WriteError::Invalid(format!(
                    "the original value of `{c}` is needed to detect concurrent changes"
                )));
            }
        }
        Ok(())
    }

    fn sql_concurrency(
        &self,
        n: &NodeTypeDef,
        changed: &[(String, &Value)],
        check: &ConcurrencyCheck,
    ) -> Result<String, WriteError> {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        match (check, self.dialect) {
            (ConcurrencyCheck::RowVersion { column, value }, Dialect::SqlServer) => {
                let name = self.property(n, column)?;
                let ty = n
                    .property(&name)
                    .and_then(|p| p.data_type.as_deref())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !matches!(ty.as_str(), "rowversion" | "timestamp") {
                    return Err(WriteError::Invalid(format!(
                        "`{name}` is not a rowversion column"
                    )));
                }
                let hex = value
                    .strip_prefix("0x")
                    .or_else(|| value.strip_prefix("0X"))
                    .unwrap_or(value);
                Ok(format!(
                    "{} = {}",
                    self.q(&name),
                    key_literal(self.dialect, &KeyValue::Bytes(hex.to_ascii_lowercase()))
                ))
            }
            (ConcurrencyCheck::Xmin(x), Dialect::Postgres) if digits(x) => {
                Ok(format!("xmin = '{x}'::xid"))
            }
            (ConcurrencyCheck::OraRowscn(s), Dialect::Oracle) if digits(s) => {
                Ok(format!("ORA_ROWSCN = {s}"))
            }
            (ConcurrencyCheck::OriginalValues(orig), _) => {
                self.require_changed_columns(changed, orig)?;
                let mut conds = Vec::new();
                for (c, v) in orig {
                    let name = self.property(n, c)?;
                    if n.property(&name).is_some_and(|p| p.wide) {
                        return Err(WriteError::Invalid(format!(
                            "`{name}` is a wide column and cannot be compared; use a row version"
                        )));
                    }
                    conds.push(match v {
                        Value::Null => format!("{} IS NULL", self.q(&name)),
                        v => format!("{} = {}", self.q(&name), self.lit(v)),
                    });
                }
                Ok(conds.join(" AND "))
            }
            (other, d) => Err(WriteError::Invalid(format!(
                "{} cannot be checked on {d:?}",
                match other {
                    ConcurrencyCheck::RowVersion { .. } => "a rowversion",
                    ConcurrencyCheck::Xmin(_) => "an xmin value",
                    ConcurrencyCheck::OraRowscn(_) => "an ORA_ROWSCN value",
                    ConcurrencyCheck::OriginalValues(_) => "original values",
                }
            ))),
        }
    }

    // ---- edges --------------------------------------------------------

    fn endpoints(
        &self,
        e: &EdgeTypeDef,
        source: &NodeIdentity,
        target: &NodeIdentity,
    ) -> Result<(&'a NodeTypeDef, &'a NodeTypeDef), WriteError> {
        let s = self.node_type(&source.type_id)?;
        let t = self.node_type(&target.type_id)?;
        if e.endpoints_known() && !e.connects(&s.id, &t.id) {
            return Err(WriteError::InvalidEndpoints {
                edge: e.name.clone(),
                from: s.name.clone(),
                to: t.name.clone(),
            });
        }
        self.check_key(s, source)?;
        self.check_key(t, target)?;
        Ok((s, t))
    }

    fn create_edge(
        &mut self,
        e: &'a EdgeTypeDef,
        source: &NodeIdentity,
        target: &NodeIdentity,
        props: &[(String, Value)],
    ) -> Result<(), WriteError> {
        let (s, t) = self.endpoints(e, source, target)?;
        match &e.kind {
            EdgeTypeKind::SqlServerEdge { table } => {
                if self.dialect != Dialect::SqlServer {
                    return Err(WriteError::Unsupported(
                        "SQL Server edge tables".into(),
                        "this is not a SQL Server connection".into(),
                    ));
                }
                for n in [s, t] {
                    if !matches!(n.source, NodeSource::SqlServerNode { .. }) {
                        return Err(WriteError::InvalidEndpoints {
                            edge: e.name.clone(),
                            from: s.name.clone(),
                            to: t.name.clone(),
                        });
                    }
                }
                let (NodeStore::Sql { table: st, .. }, NodeStore::Sql { table: tt, .. }) =
                    (self.store(s)?, self.store(t)?)
                else {
                    unreachable!("SQL Server nodes");
                };
                self.statements
                    .push(self.exactly_one(&[(s, source), (t, target)])?);
                let mut cols = vec!["$from_id".to_string(), "$to_id".to_string()];
                let mut vals = vec![
                    format!("{}.$node_id", self.q("s")),
                    format!("{}.$node_id", self.q("t")),
                ];
                for (c, v) in props {
                    cols.push(self.q(&edge_property(e, c)?));
                    vals.push(self.lit(v));
                }
                self.statements.push(stmt(
                    format!(
                        "INSERT INTO {} ({})\nSELECT {}\nFROM {} AS {}\nCROSS JOIN {} AS {}\nWHERE {}\n  AND {}",
                        self.table(table),
                        cols.join(", "),
                        vals.join(", "),
                        self.table(st),
                        self.q("s"),
                        self.table(tt),
                        self.q("t"),
                        self.sql_key_where(s, source, Some("s"))?,
                        self.sql_key_where(t, target, Some("t"))?
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::EndpointNotResolved,
                    "the insert did not add exactly one edge",
                ));
                if !e.endpoints_known() {
                    self.notes.push(format!(
                        "{} has no edge constraint: any node types can be linked",
                        e.name
                    ));
                }
            }
            EdgeTypeKind::ForeignKey { .. } => {
                let assign = self.fk_assignment(e, s, t, target)?;
                self.statements.push(self.exactly_one(&[(t, target)])?);
                let NodeStore::Sql { table, .. } = self.editable(s)? else {
                    unreachable!("relational FK");
                };
                let sets: Vec<String> = assign
                    .iter()
                    .map(|(c, k)| format!("{} = {}", self.q(c), key_literal(self.dialect, k)))
                    .collect();
                let unset: Vec<String> = assign
                    .iter()
                    .map(|(c, _)| format!("{} IS NULL", self.q(c)))
                    .collect();
                self.statements.push(stmt(
                    format!(
                        "UPDATE {} SET {} WHERE {} AND {}",
                        self.table(table),
                        sets.join(", "),
                        self.sql_key_where(s, source, None)?,
                        unset.join(" AND ")
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::Conflict,
                    format!(
                        "{} is already linked through {} (or no longer exists); change the \
                         endpoint instead",
                        source.display(),
                        fk_name(e)
                    ),
                ));
            }
            EdgeTypeKind::Junction {
                table,
                source_columns,
                target_columns,
                ..
            } => {
                self.statements
                    .push(self.exactly_one(&[(s, source), (t, target)])?);
                let mut cols = Vec::new();
                let mut vals = Vec::new();
                for (jc, k) in junction_values(s, source, source_columns)?
                    .into_iter()
                    .chain(junction_values(t, target, target_columns)?)
                {
                    cols.push(self.q(&jc));
                    vals.push(key_literal(self.dialect, &k));
                }
                for (c, v) in props {
                    cols.push(self.q(&edge_property(e, c)?));
                    vals.push(self.lit(v));
                }
                self.statements.push(stmt(
                    format!(
                        "INSERT INTO {} ({}) VALUES ({})",
                        self.table(table),
                        cols.join(", "),
                        vals.join(", ")
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::NotFound,
                    "the link row was not inserted",
                ));
            }
            EdgeTypeKind::CypherRel { graph, rel_type } => {
                let (NodeStore::Cypher { label: sl, .. }, NodeStore::Cypher { label: tl, .. }) =
                    (self.store(s)?, self.store(t)?)
                else {
                    return Err(WriteError::InvalidEndpoints {
                        edge: e.name.clone(),
                        from: s.name.clone(),
                        to: t.name.clone(),
                    });
                };
                let aw = self.cypher_key_where(s, source, "a")?;
                let bw = self.cypher_key_where(t, target, "b")?;
                let (sl, tl) = (cypher_ident(sl), cypher_ident(tl));
                self.statements.push(stmt(
                    self.cypher(
                        graph,
                        format!(
                            "OPTIONAL MATCH (a:{sl}) WHERE {aw} WITH count(a) AS ca \
                             OPTIONAL MATCH (b:{tl}) WHERE {bw} WITH ca, count(b) AS cb \
                             WHERE ca = 1 AND cb = 1 RETURN 1"
                        ),
                    ),
                    Expect::ResultRows(1),
                    Mismatch::EndpointNotResolved,
                    format!(
                        "{} and {} must each match exactly one node",
                        source.display(),
                        target.display()
                    ),
                ));
                self.statements.push(stmt(
                    self.cypher(
                        graph,
                        format!(
                            "MATCH (a:{sl}), (b:{tl}) WHERE {aw} AND {bw} \
                             CREATE (a)-[r:{} {}]->(b) RETURN id(r)",
                            cypher_ident(rel_type),
                            cypher_props(props)
                        ),
                    ),
                    Expect::ResultRows(1),
                    Mismatch::EndpointNotResolved,
                    "the relationship was not created exactly once",
                ));
            }
            EdgeTypeKind::PgqEdge { .. } => {
                return Err(WriteError::Unsupported(
                    "SQL/PGQ edges".into(),
                    "edit the underlying edge table".into(),
                ));
            }
            EdgeTypeKind::Join { .. } => {
                return Err(WriteError::ReadOnlyEdge(format!(
                    "{} is a configured join and is read-only",
                    e.name
                )));
            }
        }
        self.summary.push(format!(
            "Link {} → {} ({})",
            source.display(),
            target.display(),
            e.name
        ));
        Ok(())
    }

    /// FK column → value pairs that point `s` at `target`. The FK must
    /// reference the target type's key columns.
    fn fk_assignment(
        &self,
        e: &EdgeTypeDef,
        s: &NodeTypeDef,
        t: &NodeTypeDef,
        target: &NodeIdentity,
    ) -> Result<Vec<(String, KeyValue)>, WriteError> {
        let EdgeTypeKind::ForeignKey {
            from_columns,
            to_columns,
            ..
        } = &e.kind
        else {
            unreachable!("FK only");
        };
        if matches!(target.key.as_slice(), [KeyValue::Opaque(_)]) && !t.key.is_empty() {
            return Err(WriteError::Invalid(format!(
                "{} is addressed by an engine id, not its key",
                target.display()
            )));
        }
        from_columns
            .iter()
            .zip(to_columns)
            .map(|(fc, tc)| {
                let i = t.key.iter().position(|k| name_eq(k, tc)).ok_or_else(|| {
                    WriteError::Unsupported(
                        fk_name(e),
                        "it references columns that are not the target's key".into(),
                    )
                })?;
                Ok((self.property(s, fc)?, target.key[i].clone()))
            })
            .collect()
    }

    fn delete_edge(&mut self, edge: &EdgeIdentity) -> Result<(), WriteError> {
        if let EdgeIdentity::Mapped { .. } = edge {
            return Err(WriteError::ReadOnlyEdge(
                "relationships from a result mapping are read-only".into(),
            ));
        }
        let e = self.edge_type(edge.type_id())?;
        let (s, t) = self.endpoints(e, edge.source(), edge.target())?;
        let (source, target) = (edge.source(), edge.target());
        let gone = format!(
            "the relationship {} → {} no longer exists",
            source.display(),
            target.display()
        );
        match (&e.kind, edge) {
            (EdgeTypeKind::ForeignKey { .. }, EdgeIdentity::Virtual { .. }) => {
                let assign = self.fk_assignment(e, s, t, target)?;
                self.require_nullable(s, &assign, e)?;
                let NodeStore::Sql { table, .. } = self.editable(s)? else {
                    unreachable!("relational FK");
                };
                let sets: Vec<String> = assign
                    .iter()
                    .map(|(c, _)| format!("{} = NULL", self.q(c)))
                    .collect();
                let still: Vec<String> = assign
                    .iter()
                    .map(|(c, k)| format!("{} = {}", self.q(c), key_literal(self.dialect, k)))
                    .collect();
                self.statements.push(stmt(
                    format!(
                        "UPDATE {} SET {} WHERE {} AND {}",
                        self.table(table),
                        sets.join(", "),
                        self.sql_key_where(s, source, None)?,
                        still.join(" AND ")
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::Conflict,
                    gone,
                ));
            }
            (
                EdgeTypeKind::Junction {
                    table,
                    source_columns,
                    target_columns,
                    row_key,
                },
                EdgeIdentity::Virtual { row, .. },
            ) => {
                let cond = if !row.is_empty() {
                    if row.len() != row_key.len() {
                        return Err(WriteError::KeyArity {
                            type_id: e.id.to_string(),
                            expected: row_key.len(),
                            got: row.len(),
                        });
                    }
                    row_key
                        .iter()
                        .zip(row)
                        .map(|(c, k)| format!("{} = {}", self.q(c), key_literal(self.dialect, k)))
                        .collect::<Vec<_>>()
                        .join(" AND ")
                } else {
                    junction_values(s, source, source_columns)?
                        .into_iter()
                        .chain(junction_values(t, target, target_columns)?)
                        .map(|(c, k)| format!("{} = {}", self.q(&c), key_literal(self.dialect, &k)))
                        .collect::<Vec<_>>()
                        .join(" AND ")
                };
                self.statements.push(stmt(
                    format!("DELETE FROM {} WHERE {cond}", self.table(table)),
                    Expect::AffectedRows(1),
                    Mismatch::NotFound,
                    gone,
                ));
            }
            (EdgeTypeKind::SqlServerEdge { table }, EdgeIdentity::Native { key, .. }) => {
                let sql = match key.as_slice() {
                    [k] => format!(
                        "DELETE FROM {} WHERE $edge_id = {}",
                        self.table(table),
                        key_literal(self.dialect, k)
                    ),
                    [] => {
                        let (NodeStore::Sql { table: st, .. }, NodeStore::Sql { table: tt, .. }) =
                            (self.store(s)?, self.store(t)?)
                        else {
                            unreachable!("SQL Server nodes");
                        };
                        format!(
                            "DELETE FROM {} WHERE $from_id = (SELECT $node_id FROM {} WHERE {}) \
                             AND $to_id = (SELECT $node_id FROM {} WHERE {})",
                            self.table(table),
                            self.table(st),
                            self.sql_key_where(s, source, None)?,
                            self.table(tt),
                            self.sql_key_where(t, target, None)?
                        )
                    }
                    _ => {
                        return Err(WriteError::Invalid(
                            "a SQL Server edge is identified by one $edge_id".into(),
                        ));
                    }
                };
                self.statements.push(stmt(
                    sql,
                    Expect::AffectedRows(1),
                    Mismatch::NotFound,
                    format!("{gone}, or several parallel edges matched"),
                ));
            }
            (EdgeTypeKind::CypherRel { graph, rel_type }, EdgeIdentity::Native { key, .. }) => {
                let [k] = key.as_slice() else {
                    return Err(WriteError::Invalid(
                        "a graph relationship is deleted by its id".into(),
                    ));
                };
                self.statements.push(stmt(
                    self.cypher(
                        graph,
                        format!(
                            "MATCH ()-[r:{}]->() WHERE id(r) = {} WITH r, id(r) AS rid DELETE r RETURN rid",
                            cypher_ident(rel_type),
                            cypher_key(k)
                        ),
                    ),
                    Expect::ResultRows(1),
                    Mismatch::NotFound,
                    gone,
                ));
            }
            (EdgeTypeKind::Join { .. }, _) => {
                return Err(WriteError::ReadOnlyEdge(format!(
                    "{} is a configured join and is read-only",
                    e.name
                )));
            }
            (EdgeTypeKind::PgqEdge { .. }, _) => {
                return Err(WriteError::Unsupported(
                    "SQL/PGQ edges".into(),
                    "edit the underlying edge table".into(),
                ));
            }
            _ => {
                return Err(WriteError::Invalid(format!(
                    "the identity of this relationship does not match {}",
                    e.name
                )));
            }
        }
        self.summary.push(format!(
            "Unlink {} → {} ({})",
            source.display(),
            target.display(),
            e.name
        ));
        Ok(())
    }

    fn require_nullable(
        &self,
        s: &NodeTypeDef,
        assign: &[(String, KeyValue)],
        e: &EdgeTypeDef,
    ) -> Result<(), WriteError> {
        for (c, _) in assign {
            if s.property(c).is_some_and(|p| !p.nullable) {
                return Err(WriteError::Invalid(format!(
                    "`{}.{c}` is NOT NULL, so {} cannot be removed; change its endpoint or \
                     delete the {} row",
                    s.name,
                    fk_name(e),
                    s.name
                )));
            }
        }
        Ok(())
    }

    fn change_endpoint(
        &mut self,
        edge: &EdgeIdentity,
        source: &NodeIdentity,
        target: &NodeIdentity,
        props: &[(String, Value)],
    ) -> Result<(), WriteError> {
        if let EdgeIdentity::Mapped { .. } = edge {
            return Err(WriteError::ReadOnlyEdge(
                "relationships from a result mapping are read-only".into(),
            ));
        }
        let e = self.edge_type(edge.type_id())?;
        let (os, ot) = self.endpoints(e, edge.source(), edge.target())?;
        let (ns, nt) = self.endpoints(e, source, target)?;
        let moved = format!(
            "Move {} → {} to {} → {} ({})",
            edge.source().display(),
            edge.target().display(),
            source.display(),
            target.display(),
            e.name
        );
        match (&e.kind, edge) {
            // Same referencing row: one explicit FK update.
            (EdgeTypeKind::ForeignKey { .. }, EdgeIdentity::Virtual { .. })
                if edge.source() == source =>
            {
                let old = self.fk_assignment(e, os, ot, edge.target())?;
                let new = self.fk_assignment(e, ns, nt, target)?;
                self.statements.push(self.exactly_one(&[(nt, target)])?);
                let NodeStore::Sql { table, .. } = self.editable(ns)? else {
                    unreachable!("relational FK");
                };
                let sets: Vec<String> = new
                    .iter()
                    .map(|(c, k)| format!("{} = {}", self.q(c), key_literal(self.dialect, k)))
                    .collect();
                let was: Vec<String> = old
                    .iter()
                    .map(|(c, k)| format!("{} = {}", self.q(c), key_literal(self.dialect, k)))
                    .collect();
                self.statements.push(stmt(
                    format!(
                        "UPDATE {} SET {} WHERE {} AND {}",
                        self.table(table),
                        sets.join(", "),
                        self.sql_key_where(ns, source, None)?,
                        was.join(" AND ")
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::Conflict,
                    format!(
                        "{} no longer points at {}",
                        source.display(),
                        edge.target().display()
                    ),
                ));
            }
            // A junction row keeps its payload: update its endpoint columns.
            (
                EdgeTypeKind::Junction {
                    table,
                    source_columns,
                    target_columns,
                    row_key,
                },
                EdgeIdentity::Virtual { row, .. },
            ) => {
                self.statements
                    .push(self.exactly_one(&[(ns, source), (nt, target)])?);
                let sets: Vec<String> = junction_values(ns, source, source_columns)?
                    .into_iter()
                    .chain(junction_values(nt, target, target_columns)?)
                    .map(|(c, k)| format!("{} = {}", self.q(&c), key_literal(self.dialect, &k)))
                    .collect();
                let old: Vec<(String, KeyValue)> = if row.len() == row_key.len() && !row.is_empty()
                {
                    row_key.iter().cloned().zip(row.iter().cloned()).collect()
                } else {
                    junction_values(os, edge.source(), source_columns)?
                        .into_iter()
                        .chain(junction_values(ot, edge.target(), target_columns)?)
                        .collect()
                };
                let cond: Vec<String> = old
                    .iter()
                    .map(|(c, k)| format!("{} = {}", self.q(c), key_literal(self.dialect, k)))
                    .collect();
                self.statements.push(stmt(
                    format!(
                        "UPDATE {} SET {} WHERE {}",
                        self.table(table),
                        sets.join(", "),
                        cond.join(" AND ")
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::NotFound,
                    "the link row no longer exists",
                ));
            }
            // Everything else: reviewed delete, then insert. Native edge ids
            // change.
            _ => {
                self.delete_edge(edge)?;
                self.summary.pop();
                self.create_edge(e, source, target, props)?;
                self.summary.pop();
                if e.kind.is_native() {
                    self.notes.push(
                        "Moving a native edge deletes it and inserts a new one; its id changes."
                            .into(),
                    );
                }
            }
        }
        self.summary.push(moved);
        Ok(())
    }

    // ---- node delete (G28) -------------------------------------------

    /// Edge types that would be left dangling or would block deleting a
    /// node of type `n`, with their review queries.
    fn dependent_reviews(
        &self,
        n: &'a NodeTypeDef,
        id: &NodeIdentity,
    ) -> Result<Vec<(ReviewQuery, &'a EdgeTypeDef)>, WriteError> {
        let mut out = Vec::new();
        let limit = REVIEW_LIMIT;
        let (top, tail) = limit_clauses(Some(self.dialect), limit + 1);
        for e in self.schema.edge_types_touching(&n.id) {
            match &e.kind {
                // Rows referencing this node. Edges where it is the
                // referencing row go away with the row itself.
                EdgeTypeKind::ForeignKey { .. } => {
                    let Some((src_id, _)) = e.endpoints.iter().find(|(_, t)| t == &n.id) else {
                        continue;
                    };
                    let src = self.node_type(src_id.as_str())?;
                    let NodeStore::Sql { table, .. } = self.store(src)? else {
                        continue;
                    };
                    if src.key.is_empty() {
                        return Err(WriteError::DependentBlocksDelete(format!(
                            "{} rows reference {} through {}, and {} has no key to review them by",
                            src.name,
                            id.display(),
                            fk_name(e),
                            src.name
                        )));
                    }
                    let assign = self.fk_assignment(e, src, n, id)?;
                    let cond: Vec<String> = assign
                        .iter()
                        .map(|(c, k)| format!("{} = {}", self.q(c), key_literal(self.dialect, k)))
                        .collect();
                    let keys: Vec<String> = src.key.iter().map(|k| self.q(k)).collect();
                    out.push((
                        ReviewQuery {
                            edge_type: e.id.clone(),
                            sql: format!(
                                "SELECT {top}{} FROM {} WHERE {} ORDER BY {}{tail}",
                                keys.join(", "),
                                self.table(table),
                                cond.join(" AND "),
                                keys.join(", ")
                            ),
                            key_columns: src.key.clone(),
                            description: format!(
                                "{} rows that reference {} ({})",
                                src.name,
                                id.display(),
                                fk_name(e)
                            ),
                            limit,
                        },
                        e,
                    ));
                }
                EdgeTypeKind::SqlServerEdge { table } => {
                    let NodeStore::Sql {
                        table: nt,
                        native: true,
                    } = self.store(n)?
                    else {
                        continue;
                    };
                    let me = format!(
                        "(SELECT $node_id FROM {} WHERE {})",
                        self.table(nt),
                        self.sql_key_where(n, id, None)?
                    );
                    let ec = self.q("edge_id");
                    out.push((
                        ReviewQuery {
                            edge_type: e.id.clone(),
                            sql: format!(
                                "SELECT {top}CAST($edge_id AS nvarchar(1000)) AS {ec} FROM {} \
                                 WHERE $from_id = {me} OR $to_id = {me} ORDER BY {ec}{tail}",
                                self.table(table)
                            ),
                            key_columns: vec!["edge_id".into()],
                            description: format!("{} edges from or to {}", e.name, id.display()),
                            limit,
                        },
                        e,
                    ));
                }
                EdgeTypeKind::CypherRel { graph, rel_type } => {
                    let NodeStore::Cypher { label, .. } = self.store(n)? else {
                        continue;
                    };
                    let w = self.cypher_key_where(n, id, "n")?;
                    out.push((
                        ReviewQuery {
                            edge_type: e.id.clone(),
                            sql: self.cypher(
                                graph,
                                format!(
                                    "MATCH (n:{})-[r:{}]-() WHERE {w} RETURN DISTINCT id(r) AS edge_id \
                                     ORDER BY edge_id LIMIT {}",
                                    cypher_ident(label),
                                    cypher_ident(rel_type),
                                    limit + 1
                                ),
                            ),
                            key_columns: vec![if self.falkor { "edge_id".into() } else { "v".into() }],
                            description: format!("{} relationships of {}", e.name, id.display()),
                            limit,
                        },
                        e,
                    ));
                }
                // Junction rows are reviewed through their FKs; PGQ edges
                // through the FKs of their tables; joins never block.
                EdgeTypeKind::Junction { .. }
                | EdgeTypeKind::PgqEdge { .. }
                | EdgeTypeKind::Join { .. } => {}
            }
        }
        Ok(out)
    }

    fn delete_node(
        &mut self,
        id: &NodeIdentity,
        confirm: &DeleteConfirmation,
    ) -> Result<(), WriteError> {
        let n = self.node_type(&id.type_id)?;
        let store = self.editable(n)?;
        self.check_key(n, id)?;
        let reviews = self.dependent_reviews(n, id)?;
        let confirmed: &[DependentEdge] = match confirm {
            DeleteConfirmation::NotReviewed if !reviews.is_empty() => {
                return Err(WriteError::DependentReviewRequired {
                    node: id.display(),
                    queries: reviews.into_iter().map(|(q, _)| q).collect(),
                });
            }
            DeleteConfirmation::NotReviewed => &[],
            DeleteConfirmation::Confirmed(d) => d,
        };
        for d in confirmed {
            if !reviews.iter().any(|(q, _)| q.edge_type == d.edge_type) {
                return Err(WriteError::Invalid(format!(
                    "`{}` is not a relationship of {}",
                    d.edge_type,
                    id.display()
                )));
            }
        }

        // 1. Remove exactly the confirmed dependents.
        for (q, e) in &reviews {
            for d in confirmed.iter().filter(|d| d.edge_type == q.edge_type) {
                self.statements.push(self.remove_dependent(n, id, e, d)?);
            }
        }
        // 2. Nothing else may still depend on the node.
        for (q, _) in &reviews {
            self.statements.push(stmt(
                q.sql.clone(),
                Expect::ResultRows(0),
                Mismatch::UnconfirmedDependents,
                format!(
                    "{} has dependents that were not reviewed: {}",
                    id.display(),
                    q.description
                ),
            ));
        }
        // 3. Delete the node itself.
        let gone = format!("{} no longer exists", id.display());
        match store {
            NodeStore::Sql { table, .. } => self.statements.push(stmt(
                format!(
                    "DELETE FROM {} WHERE {}",
                    self.table(table),
                    self.sql_key_where(n, id, None)?
                ),
                Expect::AffectedRows(1),
                Mismatch::NotFound,
                gone,
            )),
            NodeStore::Cypher { graph, label } => {
                // Plain DELETE (never DETACH), guarded in the same statement
                // so no relationship of any type is removed with the node.
                let w = self.cypher_key_where(n, id, "n")?;
                self.statements.push(stmt(
                    self.cypher(
                        graph,
                        format!(
                            "MATCH (n:{}) WHERE {w} OPTIONAL MATCH (n)-[r]-() \
                             WITH n, count(r) AS deps WHERE deps = 0 DELETE n RETURN 1",
                            cypher_ident(label)
                        ),
                    ),
                    Expect::ResultRows(1),
                    Mismatch::UnconfirmedDependents,
                    format!("{gone}, or it still has relationships"),
                ));
            }
        }
        self.summary.push(if confirmed.is_empty() {
            format!("Delete {}", id.display())
        } else {
            format!(
                "Delete {} after removing {} confirmed relationship{}",
                id.display(),
                confirmed.len(),
                if confirmed.len() == 1 { "" } else { "s" }
            )
        });
        Ok(())
    }

    fn remove_dependent(
        &self,
        n: &NodeTypeDef,
        id: &NodeIdentity,
        e: &EdgeTypeDef,
        d: &DependentEdge,
    ) -> Result<PlannedStatement, WriteError> {
        let gone = "a confirmed relationship changed or no longer exists";
        match &e.kind {
            EdgeTypeKind::ForeignKey { .. } => {
                let Some((src_id, _)) = e.endpoints.iter().find(|(_, t)| t == &n.id) else {
                    unreachable!("reviewed FK");
                };
                let src = self.node_type(src_id.as_str())?;
                let NodeStore::Sql { table, .. } = self.store(src)? else {
                    unreachable!("reviewed FK");
                };
                let src_id = NodeIdentity::new(id.scope.clone(), src.id.as_str(), d.key.clone());
                let assign = self.fk_assignment(e, src, n, id)?;
                let still: Vec<String> = assign
                    .iter()
                    .map(|(c, k)| format!("{} = {}", self.q(c), key_literal(self.dialect, k)))
                    .collect();
                // The row must be the confirmed one *and* still reference
                // this node (identical conditions are written once).
                let mut conds = self.sql_key_parts(src, &src_id, None)?;
                for c in &still {
                    if !conds.contains(c) {
                        conds.push(c.clone());
                    }
                }
                let conds = conds.join(" AND ");
                // A junction row *is* the relationship: delete it.
                let is_junction = self.schema.edge_types.iter().any(
                    |j| matches!(&j.kind, EdgeTypeKind::Junction { table: jt, .. } if jt == table),
                );
                if is_junction {
                    return Ok(stmt(
                        format!("DELETE FROM {} WHERE {conds}", self.table(table)),
                        Expect::AffectedRows(1),
                        Mismatch::Conflict,
                        gone,
                    ));
                }
                if let Err(WriteError::Invalid(_)) = self.require_nullable(src, &assign, e) {
                    return Err(WriteError::DependentBlocksDelete(format!(
                        "{} {} references {} through {}, whose columns are NOT NULL; delete or \
                         re-point that row first",
                        src.name,
                        src_id.display(),
                        id.display(),
                        fk_name(e)
                    )));
                }
                let sets: Vec<String> = assign
                    .iter()
                    .map(|(c, _)| format!("{} = NULL", self.q(c)))
                    .collect();
                Ok(stmt(
                    format!(
                        "UPDATE {} SET {} WHERE {conds}",
                        self.table(table),
                        sets.join(", ")
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::Conflict,
                    gone,
                ))
            }
            EdgeTypeKind::SqlServerEdge { table } => {
                let [k] = d.key.as_slice() else {
                    return Err(WriteError::Invalid(
                        "a SQL Server edge is identified by one $edge_id".into(),
                    ));
                };
                Ok(stmt(
                    format!(
                        "DELETE FROM {} WHERE $edge_id = {}",
                        self.table(table),
                        key_literal(self.dialect, k)
                    ),
                    Expect::AffectedRows(1),
                    Mismatch::Conflict,
                    gone,
                ))
            }
            EdgeTypeKind::CypherRel { graph, rel_type } => {
                let [k] = d.key.as_slice() else {
                    return Err(WriteError::Invalid(
                        "a graph relationship is deleted by its id".into(),
                    ));
                };
                Ok(stmt(
                    self.cypher(
                        graph,
                        format!(
                            "MATCH ()-[r:{}]->() WHERE id(r) = {} WITH r, id(r) AS rid DELETE r RETURN rid",
                            cypher_ident(rel_type),
                            cypher_key(k)
                        ),
                    ),
                    Expect::ResultRows(1),
                    Mismatch::Conflict,
                    gone,
                ))
            }
            _ => unreachable!("only reviewed kinds"),
        }
    }
}

fn fk_name(e: &EdgeTypeDef) -> String {
    match &e.kind {
        EdgeTypeKind::ForeignKey { constraint, .. } => constraint.clone(),
        _ => e.name.clone(),
    }
}

fn edge_property(e: &EdgeTypeDef, name: &str) -> Result<String, WriteError> {
    e.properties
        .iter()
        .find(|p| name_eq(&p.name, name))
        .map(|p| p.name.clone())
        .ok_or_else(|| WriteError::UnknownProperty {
            type_id: e.id.to_string(),
            property: name.to_string(),
        })
}

/// Junction column → key value pairs for one endpoint.
fn junction_values(
    n: &NodeTypeDef,
    id: &NodeIdentity,
    pairs: &[(String, String)],
) -> Result<Vec<(String, KeyValue)>, WriteError> {
    pairs
        .iter()
        .map(|(jc, kc)| {
            let i = n.key.iter().position(|k| name_eq(k, kc)).ok_or_else(|| {
                WriteError::Unsupported(
                    format!("linking {}", n.name),
                    "the link table references columns that are not its key".into(),
                )
            })?;
            id.key
                .get(i)
                .cloned()
                .map(|k| (jc.clone(), k))
                .ok_or_else(|| WriteError::KeyArity {
                    type_id: n.id.to_string(),
                    expected: n.key.len(),
                    got: id.key.len(),
                })
        })
        .collect()
}

fn cypher_props(values: &[(String, Value)]) -> String {
    let parts: Vec<String> = values
        .iter()
        .map(|(k, v)| format!("{}: {}", cypher_ident(k), cypher_value(v)))
        .collect();
    format!("{{{}}}", parts.join(", "))
}

/// A value for the summary line (long text shortened, never the SQL).
fn short(v: &Value) -> String {
    let s = match v {
        Value::String(s) => format!("'{s}'"),
        other => other.to_string(),
    };
    if s.chars().count() > 40 {
        format!("{}…", s.chars().take(39).collect::<String>())
    } else {
        s
    }
}

#[cfg(test)]
#[path = "writes_tests.rs"]
mod tests;
