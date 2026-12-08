//! [`StudioSchema`]: the node and edge types the Studio can show, from any
//! graph mode (spec §5, §6).
//!
//! A node type is a table/view (relational), a node table or vertex table
//! (native), a label (AGE, FalkorDB), or a result mapping. An edge type is a
//! native edge table/label, a foreign key, a junction table, or a configured
//! join. The compiler routes each hop through the adapter its edge type
//! names (hybrid mode, §5.4).
//!
//! Endpoint knowledge is explicit: `endpoints` lists *declared* (source,
//! target) node-type pairs. An unconstrained native edge has none, and the
//! Studio says "endpoints unknown" instead of inventing them; pairs seen in
//! bounded samples go in `observed_endpoints`, never in `endpoints` (§5.1).

use serde::{Deserialize, Serialize};
use sqlly_lang::graph::{GraphDialect, TableRef, name_eq};
use std::fmt;

/// Stable type id: `"dbo.Customer"`, `"fk:dbo.Order.FK_Order_Customer"`,
/// `"age:Person"`. Built by the adapters; compared case-sensitively.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TypeId(pub String);

impl TypeId {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TypeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// One column/property of a type.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PropertyInfo {
    pub name: String,
    /// Engine type text (`nvarchar(100)`, `integer`, `agtype`).
    pub data_type: Option<String>,
    pub nullable: bool,
    /// Wide values (text/blob/json/xml) are fetched on inspection only.
    pub wide: bool,
    /// Part of an index whose leading column this is (prefix/exact search
    /// can use it; spec §7 warns on broad scans otherwise).
    pub indexed: bool,
}

/// Where a node type's rows live and how they are addressed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeSource {
    /// A table or view, addressed by `key` columns.
    Table { table: TableRef },
    /// SQL Server `AS NODE` table: addressed by `key` columns when it has a
    /// unique key, else by `$node_id`.
    SqlServerNode { table: TableRef },
    /// A SQL/PGQ vertex table inside property graph `graph`.
    PgqVertex {
        graph: TableRef,
        alias: String,
        label: String,
        table: TableRef,
    },
    /// An AGE or FalkorDB label inside graph `graph`.
    CypherLabel { graph: String, label: String },
    /// A configured query (read-only projection).
    Query { name: String, sql: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeTypeDef {
    pub id: TypeId,
    /// Display name (`Customer`).
    pub name: String,
    pub source: NodeSource,
    /// Key columns in order. Empty means no stable identity: the type is
    /// read-only and shown with a warning (§5.2).
    pub key: Vec<String>,
    /// Column used as the caption, if any (else the key).
    pub caption: Option<String>,
    pub properties: Vec<PropertyInfo>,
    /// Estimated row count from catalog statistics, when cheap to get.
    pub estimated_rows: Option<u64>,
    /// Rows may be edited from the Studio (has a key, is a base table, the
    /// connection allows writes is checked separately).
    pub editable: bool,
}

impl NodeTypeDef {
    pub fn property(&self, name: &str) -> Option<&PropertyInfo> {
        self.properties.iter().find(|p| name_eq(&p.name, name))
    }
}

/// How an edge type is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum EdgeTypeKind {
    /// SQL Server `AS EDGE` table.
    SqlServerEdge { table: TableRef },
    /// SQL/PGQ edge table inside property graph `graph`.
    PgqEdge {
        graph: TableRef,
        alias: String,
        label: String,
        table: TableRef,
    },
    /// AGE / FalkorDB relationship type.
    CypherRel { graph: String, rel_type: String },
    /// Foreign key: from the referencing row (`from_columns` on the source
    /// type's table) to the referenced row (`to_columns` on the target).
    /// Every column is used; composite order is preserved (G12).
    ForeignKey {
        constraint: String,
        from_columns: Vec<String>,
        to_columns: Vec<String>,
        /// Any FK column is nullable: a NULL component means no edge.
        nullable: bool,
        /// The constraint is disabled or not trusted (`WITH NOCHECK`,
        /// `NOT VALID`, MySQL `foreign_key_checks`): links may be dangling.
        trusted: bool,
    },
    /// A junction table shown as a direct relationship: `table` references
    /// the source via `source_fk` and the target via `target_fk`. Payload
    /// columns become edge properties (G15).
    Junction {
        table: TableRef,
        /// (junction column, source type key column) pairs.
        source_columns: Vec<(String, String)>,
        /// (junction column, target type key column) pairs.
        target_columns: Vec<(String, String)>,
        /// Junction table key (for distinct edge identities).
        row_key: Vec<String>,
    },
    /// A user-defined join (perspective configured, read-only).
    Join {
        /// (source column, target column) equalities.
        on: Vec<(String, String)>,
    },
}

impl EdgeTypeKind {
    pub fn is_native(&self) -> bool {
        matches!(
            self,
            EdgeTypeKind::SqlServerEdge { .. }
                | EdgeTypeKind::PgqEdge { .. }
                | EdgeTypeKind::CypherRel { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeTypeDef {
    pub id: TypeId,
    /// Display name (`PLACED`, `Order → Customer (FK_Order_Customer)`).
    pub name: String,
    pub kind: EdgeTypeKind,
    /// Declared (source, target) node types. Empty = unconstrained/unknown.
    pub endpoints: Vec<(TypeId, TypeId)>,
    /// Pairs seen in bounded samples. Shown dashed, never treated as
    /// constraints.
    pub observed_endpoints: Vec<(TypeId, TypeId)>,
    pub properties: Vec<PropertyInfo>,
    /// Edge key columns, when the stored edge has its own key: the SQL/PGQ
    /// edge table `KEY`, a SQL Server edge table's primary key. Empty means
    /// the engine id (`$edge_id`, Cypher `id(r)`) or, for virtual edges,
    /// the endpoints identify the edge. Added by S1 (additive).
    #[serde(default)]
    pub key: Vec<String>,
}

impl EdgeTypeDef {
    pub fn endpoints_known(&self) -> bool {
        !self.endpoints.is_empty()
    }

    /// Short caption for the canvas and the inspector's relationship lists,
    /// where [`Self::name`] (`Order → Address (FK_Order_BillTo)`) is too long
    /// to read: a foreign key's referencing column(s) without an `_id` / `Id`
    /// suffix (`bill_to_address`), a junction's table name, else the name.
    pub fn short_label(&self) -> String {
        match &self.kind {
            EdgeTypeKind::ForeignKey { from_columns, .. } if !from_columns.is_empty() => {
                from_columns
                    .iter()
                    .map(|c| strip_id_suffix(c))
                    .collect::<Vec<_>>()
                    .join(", ")
            }
            EdgeTypeKind::Junction { table, .. } => table.name.clone(),
            _ => self.name.clone(),
        }
    }

    /// [`Self::short_label`] with the referencing type in front for a
    /// foreign key (`invoice.order`), so the inspector's list of one node's
    /// relationships tells apart the several tables that reference it.
    pub fn qualified_label(&self) -> String {
        match (&self.kind, self.endpoints.first()) {
            (EdgeTypeKind::ForeignKey { .. }, Some((source, _))) => {
                let table = source
                    .as_str()
                    .rsplit('.')
                    .next()
                    .unwrap_or(source.as_str());
                format!("{table}.{}", self.short_label())
            }
            _ => self.short_label(),
        }
    }

    /// Whether this edge type may connect `source` to `target` as declared.
    pub fn connects(&self, source: &TypeId, target: &TypeId) -> bool {
        self.endpoints
            .iter()
            .any(|(s, t)| s == source && t == target)
    }
}

/// `customer_id` → `customer`, `CustomerID` → `Customer`; a column that is
/// only the suffix (`id`) stays as it is.
fn strip_id_suffix(column: &str) -> String {
    for suffix in ["_id", "_ID", "_Id", "ID", "Id"] {
        if let Some(stem) = column.strip_suffix(suffix)
            && !stem.is_empty()
        {
            return stem.to_string();
        }
    }
    column.to_string()
}

/// Metadata problems the explorer shows next to the type (§5.2, §6).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SchemaWarning {
    /// No primary key or unique constraint: read-only projection.
    NoStableKey { type_id: TypeId },
    /// FK is disabled or untrusted.
    UntrustedForeignKey { type_id: TypeId },
    /// Endpoints of a native edge type are not constrained.
    UnconstrainedEdge { type_id: TypeId },
    /// Metadata was partly hidden by permissions (G04).
    PartialMetadata { detail: String },
    /// A property graph's element could not be mapped.
    Unmapped { detail: String },
}

/// Everything the explorer panel, the search bar, the pattern builder and
/// the compiler know about one database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StudioSchema {
    /// The native graph this schema was loaded from (graph name for SQL/PGQ,
    /// AGE and FalkorDB; `None` for SQL Server and relational).
    pub graph: Option<String>,
    pub dialect: Option<GraphDialect>,
    pub node_types: Vec<NodeTypeDef>,
    pub edge_types: Vec<EdgeTypeDef>,
    pub warnings: Vec<SchemaWarning>,
    /// Set when catalog visibility was limited (G04): the schema may be
    /// incomplete and the UI says so.
    pub partial: bool,
}

impl StudioSchema {
    pub fn node_type(&self, id: &TypeId) -> Option<&NodeTypeDef> {
        self.node_types.iter().find(|t| &t.id == id)
    }

    pub fn edge_type(&self, id: &TypeId) -> Option<&EdgeTypeDef> {
        self.edge_types.iter().find(|t| &t.id == id)
    }

    /// Node type by display name or id, case-insensitively (search tokens).
    pub fn find_node_type(&self, name: &str) -> Option<&NodeTypeDef> {
        self.node_types
            .iter()
            .find(|t| name_eq(&t.name, name) || name_eq(t.id.as_str(), name))
    }

    pub fn find_edge_type(&self, name: &str) -> Option<&EdgeTypeDef> {
        self.edge_types
            .iter()
            .find(|t| name_eq(&t.name, name) || name_eq(t.id.as_str(), name))
    }

    /// Edge types touching `node` as declared source or target, plus every
    /// unconstrained edge type (which may touch anything).
    pub fn edge_types_touching(&self, node: &TypeId) -> Vec<&EdgeTypeDef> {
        self.edge_types
            .iter()
            .filter(|e| {
                !e.endpoints_known() || e.endpoints.iter().any(|(s, t)| s == node || t == node)
            })
            .collect()
    }

    /// Whether `edge` is a foreign key from a junction table, seen from a
    /// node type other than the junction itself. The junction relationship
    /// already links the two ends, so expanding "all" from either end skips
    /// the junction rows; expanding the junction row still follows them.
    pub fn is_junction_leg(&self, edge: &EdgeTypeDef, from: &TypeId) -> bool {
        let EdgeTypeKind::ForeignKey { .. } = edge.kind else {
            return false;
        };
        let Some((owner, _)) = edge.endpoints.first() else {
            return false;
        };
        if owner == from {
            return false;
        }
        let Some(NodeSource::Table { table }) = self.node_type(owner).map(|n| &n.source) else {
            return false;
        };
        self.edge_types
            .iter()
            .any(|e| matches!(&e.kind, EdgeTypeKind::Junction { table: jt, .. } if jt == table))
    }

    /// Merge another schema in (hybrid perspectives: native graph types plus
    /// relational types). Ids already present are kept, not replaced.
    pub fn merge(&mut self, other: StudioSchema) {
        for n in other.node_types {
            if self.node_type(&n.id).is_none() {
                self.node_types.push(n);
            }
        }
        for e in other.edge_types {
            if self.edge_type(&e.id).is_none() {
                self.edge_types.push(e);
            }
        }
        self.warnings.extend(other.warnings);
        self.partial |= other.partial;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fk(columns: &[&str]) -> EdgeTypeDef {
        EdgeTypeDef {
            id: TypeId::new("fk:dbo.Order.FK"),
            name: "Order → Address (FK_Order_BillTo)".into(),
            kind: EdgeTypeKind::ForeignKey {
                constraint: "FK_Order_BillTo".into(),
                from_columns: columns.iter().map(|c| c.to_string()).collect(),
                to_columns: vec!["AddressID".into()],
                nullable: false,
                trusted: true,
            },
            endpoints: Vec::new(),
            observed_endpoints: Vec::new(),
            properties: Vec::new(),
            key: Vec::new(),
        }
    }

    #[test]
    fn short_label_names_a_foreign_key_by_its_column() {
        assert_eq!(fk(&["bill_to_address_id"]).short_label(), "bill_to_address");
        assert_eq!(fk(&["ShipToAddressID"]).short_label(), "ShipToAddress");
        assert_eq!(fk(&["id"]).short_label(), "id");
        assert_eq!(
            fk(&["tenant_id", "region_code"]).short_label(),
            "tenant, region_code"
        );
        let mut native = fk(&["x"]);
        native.kind = EdgeTypeKind::CypherRel {
            graph: "g".into(),
            rel_type: "ROUTE".into(),
        };
        native.name = "ROUTE".into();
        assert_eq!(native.short_label(), "ROUTE");
        let mut bill = fk(&["bill_to_address_id"]);
        bill.endpoints = vec![(
            TypeId::new("sales.sales_order"),
            TypeId::new("sales.customer_address"),
        )];
        assert_eq!(bill.qualified_label(), "sales_order.bill_to_address");
    }
}
