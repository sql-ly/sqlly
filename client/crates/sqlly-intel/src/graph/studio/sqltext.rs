//! Statement text helpers for Studio-generated SQL and Cypher.
//!
//! Unlike [`crate::graph::sqlgen::quote_ident`], which quotes only when an
//! engine would otherwise fold or misread a name, these helpers *always*
//! quote: every identifier the Studio writes has been checked against the
//! [`super::StudioSchema`] and is emitted with the schema's exact spelling,
//! so quoting can never change which object it names (G16). Values go
//! through one escaped-literal function per dialect (G17).

use super::identity::KeyValue;
use crate::graph::sqlgen::sql_literal;
use serde_json::Value;
use sqlly_lang::graph::TableRef;
use sqlly_lang::sqlmodel::Dialect;

/// Quote one identifier for `dialect`, doubling the closing delimiter.
pub fn quote_ident(dialect: Dialect, name: &str) -> String {
    match dialect {
        Dialect::SqlServer => format!("[{}]", name.replace(']', "]]")),
        Dialect::MySql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// `"schema"."table"` (or just `"table"`), always quoted.
pub fn quote_table(dialect: Dialect, table: &TableRef) -> String {
    match table.schema.as_deref().filter(|s| !s.is_empty()) {
        Some(s) => format!(
            "{}.{}",
            quote_ident(dialect, s),
            quote_ident(dialect, &table.name)
        ),
        None => quote_ident(dialect, &table.name),
    }
}

/// `alias.column`, both quoted.
pub fn qualified(dialect: Dialect, alias: &str, column: &str) -> String {
    format!(
        "{}.{}",
        quote_ident(dialect, alias),
        quote_ident(dialect, column)
    )
}

/// A JSON value as an escaped SQL literal.
pub fn value_literal(dialect: Dialect, v: &Value) -> String {
    sql_literal(Some(dialect), v)
}

fn is_hex(s: &str) -> bool {
    s.len().is_multiple_of(2) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Plain decimal text: optional `-`, digits, optional `.digits`.
pub fn is_decimal(s: &str) -> bool {
    let body = s.strip_prefix('-').unwrap_or(s);
    let mut parts = body.splitn(2, '.');
    let int = parts.next().unwrap_or("");
    let frac = parts.next();
    !int.is_empty()
        && int.bytes().all(|b| b.is_ascii_digit())
        && frac.is_none_or(|f| !f.is_empty() && f.bytes().all(|b| b.is_ascii_digit()))
}

/// A typed key component as an escaped SQL literal. Decimal text that is not
/// a plain number and bytes that are not hex fall back to string literals,
/// so a malformed value can never become SQL.
pub fn key_literal(dialect: Dialect, k: &KeyValue) -> String {
    match k {
        KeyValue::Int(i) => i.to_string(),
        KeyValue::Decimal(s) if is_decimal(s) => s.clone(),
        KeyValue::Bool(b) => value_literal(dialect, &Value::Bool(*b)),
        KeyValue::Bytes(h) if is_hex(h) => match dialect {
            Dialect::SqlServer => format!("0x{h}"),
            Dialect::Postgres => format!("'\\x{h}'::bytea"),
            Dialect::Oracle => format!("HEXTORAW('{h}')"),
            Dialect::MySql | Dialect::Sqlite => format!("X'{h}'"),
        },
        KeyValue::Decimal(s)
        | KeyValue::Text(s)
        | KeyValue::Uuid(s)
        | KeyValue::Temporal(s)
        | KeyValue::Bytes(s)
        | KeyValue::Opaque(s) => value_literal(dialect, &Value::String(s.clone())),
    }
}

/// Cypher identifier (label, relationship type, property), always
/// back-quoted.
pub fn cypher_ident(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

/// Cypher string literal.
pub fn cypher_string(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// A JSON value as a Cypher literal.
pub fn cypher_value(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => cypher_string(s),
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(cypher_value)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", cypher_ident(k), cypher_value(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// A typed key component as a Cypher literal. Opaque ids (AGE graphid,
/// FalkorDB ids) are integers when they parse as one.
pub fn cypher_key(k: &KeyValue) -> String {
    match k {
        KeyValue::Int(i) => i.to_string(),
        KeyValue::Bool(b) => b.to_string(),
        KeyValue::Opaque(s) | KeyValue::Decimal(s) if s.parse::<i64>().is_ok() => s.clone(),
        other => cypher_value(&other.as_json()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Undo `quote_ident`: strips the delimiters and un-doubles the closing
    /// one. `None` when a lone closing delimiter appears inside, which would
    /// mean the name escaped its quotes.
    fn unquote(dialect: Dialect, q: &str) -> Option<String> {
        let (open, close) = match dialect {
            Dialect::SqlServer => ('[', ']'),
            Dialect::MySql => ('`', '`'),
            _ => ('"', '"'),
        };
        let inner = q.strip_prefix(open)?.strip_suffix(close)?;
        let mut out = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == close && chars.next() != Some(close) {
                return None;
            }
            out.push(c);
        }
        Some(out)
    }

    #[test]
    fn brackets_and_spaces_are_quoted() {
        assert_eq!(
            quote_ident(Dialect::SqlServer, "Order]Line x"),
            "[Order]]Line x]"
        );
        assert_eq!(quote_ident(Dialect::Postgres, "a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_ident(Dialect::MySql, "a`b"), "`a``b`");
        assert_eq!(
            quote_table(Dialect::SqlServer, &TableRef::new(Some("dbo"), "Order")),
            "[dbo].[Order]"
        );
    }

    #[test]
    fn malformed_bytes_and_decimals_become_strings() {
        assert_eq!(
            key_literal(Dialect::SqlServer, &KeyValue::Bytes("zz'".into())),
            "N'zz'''"
        );
        assert_eq!(
            key_literal(Dialect::Postgres, &KeyValue::Decimal("1;drop".into())),
            "'1;drop'"
        );
        assert_eq!(
            key_literal(Dialect::Postgres, &KeyValue::Decimal("-1.50".into())),
            "-1.50"
        );
        assert_eq!(
            key_literal(Dialect::SqlServer, &KeyValue::Bytes("0aff".into())),
            "0x0aff"
        );
    }

    #[test]
    fn cypher_strings_escape_quotes() {
        assert_eq!(cypher_string("it's \\"), "'it\\'s \\\\'");
        assert_eq!(cypher_ident("we`ird"), "`we``ird`");
    }

    proptest! {
        #[test]
        fn identifiers_never_escape_quoting(name in ".{0,12}") {
            for d in Dialect::ALL {
                let q = quote_ident(d, &name);
                prop_assert_eq!(unquote(d, &q), Some(name.clone()));
            }
        }

        #[test]
        fn text_literals_stay_one_literal(s in ".{0,12}") {
            for d in [Dialect::SqlServer, Dialect::Postgres, Dialect::Oracle, Dialect::Sqlite] {
                let lit = key_literal(d, &KeyValue::Text(s.clone()));
                let body = lit.trim_start_matches('N');
                let inner = &body[1..body.len() - 1];
                // Every quote inside the literal is doubled.
                prop_assert!(!inner.replace("''", "").contains('\''));
            }
        }
    }
}
