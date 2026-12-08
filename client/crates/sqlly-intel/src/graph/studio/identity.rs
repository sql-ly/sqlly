//! Node and edge identities (spec §14, tests G06, G14).
//!
//! An identity is scoped to a connection and database, then to a type
//! (table, edge table, FK relationship or result mapping), then to typed key
//! values in key order. Native graph ids (`$node_id`, AGE graphid, FalkorDB
//! ids, SQL/PGQ element keys) are opaque and only meaningful inside their
//! source database; they are never treated as business keys.
//!
//! [`NodeIdentity::canonical`] / [`EdgeIdentity::canonical`] give one string
//! per identity for maps and persistence. The encoding escapes every
//! component, so two different identities never produce the same string
//! (property-tested in `identity_tests`).

use serde::{Deserialize, Serialize};
use std::fmt;

/// Which server and database a node came from. Scene and cache entries are
/// keyed by this, so results from another connection or database can never
/// merge into the current scene (G11).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SourceScope {
    /// The connection profile id (never the connection string).
    pub connection: String,
    pub database: String,
}

impl SourceScope {
    pub fn new(connection: impl Into<String>, database: impl Into<String>) -> Self {
        Self {
            connection: connection.into(),
            database: database.into(),
        }
    }
}

/// One typed key component. Keeps the type so `42` (int) and `'42'` (text)
/// stay distinct, and so generated SQL binds the right type.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub enum KeyValue {
    Int(i64),
    /// Decimal and big integers, as their exact text.
    Decimal(String),
    Text(String),
    /// Uuid, as lower-case hyphenated text.
    Uuid(String),
    /// Dates and timestamps, ISO-8601 text.
    Temporal(String),
    /// Binary, lower-case hex.
    Bytes(String),
    Bool(bool),
    /// An engine-opaque native id (SQL Server `$node_id` JSON, AGE graphid,
    /// FalkorDB internal id). Only valid in its source database.
    Opaque(String),
}

impl KeyValue {
    pub fn as_json(&self) -> serde_json::Value {
        use serde_json::Value;
        match self {
            KeyValue::Int(i) => Value::from(*i),
            KeyValue::Bool(b) => Value::Bool(*b),
            KeyValue::Decimal(s)
            | KeyValue::Text(s)
            | KeyValue::Uuid(s)
            | KeyValue::Temporal(s)
            | KeyValue::Bytes(s)
            | KeyValue::Opaque(s) => Value::String(s.clone()),
        }
    }

    /// Best-effort conversion from a result cell value. `None` for SQL NULL:
    /// a key with a NULL component is not an identity (G12).
    pub fn from_json(v: &serde_json::Value) -> Option<KeyValue> {
        use serde_json::Value;
        match v {
            Value::Null => None,
            Value::Bool(b) => Some(KeyValue::Bool(*b)),
            Value::Number(n) => Some(match n.as_i64() {
                Some(i) => KeyValue::Int(i),
                None => KeyValue::Decimal(n.to_string()),
            }),
            Value::String(s) => Some(KeyValue::Text(s.clone())),
            other => Some(KeyValue::Opaque(other.to_string())),
        }
    }

    fn tag(&self) -> &'static str {
        match self {
            KeyValue::Int(_) => "i",
            KeyValue::Decimal(_) => "d",
            KeyValue::Text(_) => "s",
            KeyValue::Uuid(_) => "u",
            KeyValue::Temporal(_) => "t",
            KeyValue::Bytes(_) => "b",
            KeyValue::Bool(_) => "o",
            KeyValue::Opaque(_) => "x",
        }
    }

    fn text(&self) -> String {
        match self {
            KeyValue::Int(i) => i.to_string(),
            KeyValue::Bool(b) => b.to_string(),
            KeyValue::Decimal(s)
            | KeyValue::Text(s)
            | KeyValue::Uuid(s)
            | KeyValue::Temporal(s)
            | KeyValue::Bytes(s)
            | KeyValue::Opaque(s) => s.clone(),
        }
    }

    /// Short human text for captions and the inspector.
    pub fn display(&self) -> String {
        self.text()
    }
}

/// Escape one component of a canonical id: `%`, `/`, `|`, `:` and `>` are
/// percent-encoded so the separators below stay unambiguous.
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '%' => out.push_str("%25"),
            '/' => out.push_str("%2F"),
            '|' => out.push_str("%7C"),
            ':' => out.push_str("%3A"),
            '>' => out.push_str("%3E"),
            '#' => out.push_str("%23"),
            c => out.push(c),
        }
    }
    out
}

fn key_text(key: &[KeyValue]) -> String {
    key.iter()
        .map(|k| format!("{}:{}", k.tag(), esc(&k.text())))
        .collect::<Vec<_>>()
        .join("|")
}

/// A node on the canvas.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct NodeIdentity {
    pub scope: SourceScope,
    /// The node type ([`super::schema::TypeId`] text): the node table,
    /// vertex table alias, AGE/FalkorDB label, or mapping name.
    pub type_id: String,
    /// Typed key in key order. For native engines that only expose an
    /// opaque id this is one [`KeyValue::Opaque`].
    pub key: Vec<KeyValue>,
}

impl NodeIdentity {
    pub fn new(scope: SourceScope, type_id: impl Into<String>, key: Vec<KeyValue>) -> Self {
        Self {
            scope,
            type_id: type_id.into(),
            key,
        }
    }

    /// `n/<conn>/<db>/<type>/<tag:value|…>`, collision-free.
    pub fn canonical(&self) -> String {
        format!(
            "n/{}/{}/{}/{}",
            esc(&self.scope.connection),
            esc(&self.scope.database),
            esc(&self.type_id),
            key_text(&self.key)
        )
    }

    /// `Type #k1, k2` for the inspector header and "copy identity".
    pub fn display(&self) -> String {
        let keys: Vec<String> = self.key.iter().map(KeyValue::display).collect();
        format!("{} #{}", self.type_id, keys.join(", "))
    }
}

impl fmt::Display for NodeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

/// An edge on the canvas. Native edges keep the engine's edge id; virtual
/// relational edges are identified by relationship + both endpoints, and the
/// two kinds have different prefixes so they can never collide (spec §9).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum EdgeIdentity {
    /// A stored edge: SQL Server edge table row, SQL/PGQ edge table key, AGE
    /// or FalkorDB relationship id.
    Native {
        scope: SourceScope,
        type_id: String,
        key: Vec<KeyValue>,
        source: NodeIdentity,
        target: NodeIdentity,
    },
    /// A foreign-key (or configured join) relationship between two rows. A
    /// junction table mapped as an edge uses `row` for the junction key so
    /// two junction rows between the same pair stay distinct (G15).
    Virtual {
        type_id: String,
        source: NodeIdentity,
        target: NodeIdentity,
        row: Vec<KeyValue>,
    },
    /// An edge from a mapped result set (spec §5.3).
    Mapped {
        mapping: String,
        type_id: String,
        key: Vec<KeyValue>,
        source: NodeIdentity,
        target: NodeIdentity,
    },
}

impl EdgeIdentity {
    pub fn source(&self) -> &NodeIdentity {
        match self {
            EdgeIdentity::Native { source, .. }
            | EdgeIdentity::Virtual { source, .. }
            | EdgeIdentity::Mapped { source, .. } => source,
        }
    }

    pub fn target(&self) -> &NodeIdentity {
        match self {
            EdgeIdentity::Native { target, .. }
            | EdgeIdentity::Virtual { target, .. }
            | EdgeIdentity::Mapped { target, .. } => target,
        }
    }

    pub fn type_id(&self) -> &str {
        match self {
            EdgeIdentity::Native { type_id, .. }
            | EdgeIdentity::Virtual { type_id, .. }
            | EdgeIdentity::Mapped { type_id, .. } => type_id,
        }
    }

    pub fn canonical(&self) -> String {
        match self {
            EdgeIdentity::Native {
                scope,
                type_id,
                key,
                source,
                target,
            } => format!(
                "e/n/{}/{}/{}/{}#{}>{}",
                esc(&scope.connection),
                esc(&scope.database),
                esc(type_id),
                key_text(key),
                esc(&source.canonical()),
                esc(&target.canonical())
            ),
            EdgeIdentity::Virtual {
                type_id,
                source,
                target,
                row,
            } => format!(
                "e/v/{}/{}#{}>{}",
                esc(type_id),
                key_text(row),
                esc(&source.canonical()),
                esc(&target.canonical())
            ),
            EdgeIdentity::Mapped {
                mapping,
                type_id,
                key,
                source,
                target,
            } => format!(
                "e/m/{}/{}/{}#{}>{}",
                esc(mapping),
                esc(type_id),
                key_text(key),
                esc(&source.canonical()),
                esc(&target.canonical())
            ),
        }
    }

    pub fn is_self_loop(&self) -> bool {
        self.source() == self.target()
    }
}

impl fmt::Display for EdgeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

#[cfg(test)]
mod identity_tests {
    use super::*;
    use proptest::prelude::*;

    fn scope() -> SourceScope {
        SourceScope::new("conn-1", "Sales")
    }

    #[test]
    fn same_key_in_two_tables_is_two_nodes() {
        let a = NodeIdentity::new(scope(), "dbo.Customer", vec![KeyValue::Int(42)]);
        let b = NodeIdentity::new(scope(), "dbo.Order", vec![KeyValue::Int(42)]);
        assert_ne!(a, b);
        assert_ne!(a.canonical(), b.canonical());
    }

    #[test]
    fn int_and_text_keys_differ() {
        let a = NodeIdentity::new(scope(), "t", vec![KeyValue::Int(42)]);
        let b = NodeIdentity::new(scope(), "t", vec![KeyValue::Text("42".into())]);
        assert_ne!(a.canonical(), b.canonical());
    }

    #[test]
    fn databases_do_not_merge() {
        let a = NodeIdentity::new(scope(), "t", vec![KeyValue::Int(1)]);
        let b = NodeIdentity::new(
            SourceScope::new("conn-1", "Other"),
            "t",
            vec![KeyValue::Int(1)],
        );
        assert_ne!(a.canonical(), b.canonical());
    }

    #[test]
    fn native_and_virtual_edges_never_collide() {
        let s = NodeIdentity::new(scope(), "p", vec![KeyValue::Int(1)]);
        let t = NodeIdentity::new(scope(), "p", vec![KeyValue::Int(2)]);
        let n = EdgeIdentity::Native {
            scope: scope(),
            type_id: "k".into(),
            key: vec![],
            source: s.clone(),
            target: t.clone(),
        };
        let v = EdgeIdentity::Virtual {
            type_id: "k".into(),
            source: s,
            target: t,
            row: vec![],
        };
        assert_ne!(n.canonical(), v.canonical());
    }

    #[test]
    fn null_is_not_a_key() {
        assert_eq!(KeyValue::from_json(&serde_json::Value::Null), None);
    }

    fn arb_key() -> impl Strategy<Value = KeyValue> {
        prop_oneof![
            any::<i64>().prop_map(KeyValue::Int),
            ".{0,6}".prop_map(KeyValue::Text),
            ".{0,6}".prop_map(KeyValue::Opaque),
            any::<bool>().prop_map(KeyValue::Bool),
        ]
    }

    fn arb_node() -> impl Strategy<Value = NodeIdentity> {
        (
            "[a-c/|:%]{0,3}",
            "[a-c/|:%]{0,3}",
            "[a-c/|:%>#]{0,4}",
            prop::collection::vec(arb_key(), 0..3),
        )
            .prop_map(|(c, d, t, k)| NodeIdentity::new(SourceScope::new(c, d), t, k))
    }

    proptest! {
        #[test]
        fn canonical_is_injective(a in arb_node(), b in arb_node()) {
            prop_assert_eq!(a == b, a.canonical() == b.canonical());
        }
    }
}
