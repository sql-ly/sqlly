//! What fields a set of documents has. Works on any store's documents, and
//! says only what was seen in them.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;

/// Paths kept. Documents keyed by an id have no end of them.
pub const MAX_PATHS: usize = 2_000;
const MAX_DEPTH: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Field {
    /// `address.city`, `items[].sku`.
    pub path: String,
    /// Documents that have the field at least once.
    pub documents: usize,
    /// How often each type was seen, most often first.
    pub types: Vec<(String, usize)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Schema {
    /// Documents looked at.
    pub documents: usize,
    /// In the order they were first seen, children after their parent.
    pub fields: Vec<Field>,
    /// More paths were seen than are kept.
    pub cut: bool,
}

#[derive(Default)]
struct Seen {
    documents: usize,
    /// Number of the last document that had it, from 1.
    last: usize,
    types: BTreeMap<&'static str, usize>,
}

pub fn describe(documents: &[Value]) -> Schema {
    let mut order: Vec<String> = Vec::new();
    let mut seen: HashMap<String, Seen> = HashMap::new();
    let mut cut = false;
    for (at, document) in documents.iter().enumerate() {
        walk(document, "", 0, &mut |path, kind| {
            if !seen.contains_key(path) {
                if order.len() >= MAX_PATHS {
                    cut = true;
                    return;
                }
                order.push(path.to_string());
            }
            let field = seen.entry(path.to_string()).or_default();
            if field.last != at + 1 {
                field.last = at + 1;
                field.documents += 1;
            }
            *field.types.entry(kind).or_default() += 1;
        });
    }
    let position: HashMap<&str, usize> = order
        .iter()
        .enumerate()
        .map(|(at, path)| (path.as_str(), at))
        .collect();
    // A field a later document adds to an object belongs beside its siblings.
    let key = |path: &str| -> Vec<usize> {
        let mut key: Vec<usize> = path
            .char_indices()
            .filter(|(at, c)| *at > 0 && matches!(c, '.' | '['))
            .filter_map(|(at, _)| position.get(&path[..at]).copied())
            .collect();
        key.extend(position.get(path));
        key
    };
    let mut fields: Vec<(Vec<usize>, Field)> = order
        .iter()
        .filter_map(|path| {
            let found = seen.get(path)?;
            let mut types: Vec<(String, usize)> = found
                .types
                .iter()
                .map(|(kind, count)| ((*kind).to_string(), *count))
                .collect();
            types.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
            Some((
                key(path),
                Field {
                    path: path.clone(),
                    documents: found.documents,
                    types,
                },
            ))
        })
        .collect();
    fields.sort_by(|a, b| a.0.cmp(&b.0));
    Schema {
        documents: documents.len(),
        fields: fields.into_iter().map(|(_, field)| field).collect(),
        cut,
    }
}

fn walk(value: &Value, path: &str, depth: usize, see: &mut dyn FnMut(&str, &'static str)) {
    if !path.is_empty() {
        see(path, type_name(value));
    }
    if depth >= MAX_DEPTH {
        return;
    }
    match value {
        Value::Object(map) if type_name(value) == "document" => {
            for (key, value) in map {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                walk(value, &path, depth + 1, see);
            }
        }
        Value::Array(items) => {
            let path = format!("{path}[]");
            for item in items {
                walk(item, &path, depth + 1, see);
            }
        }
        _ => {}
    }
}

/// The type of a value in extended JSON.
pub fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_f64() => "double",
        Value::Number(_) => "integer",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(map) => match map.keys().next().map(String::as_str) {
            Some(key) if map.len() == 1 => match key {
                "$oid" => "objectId",
                "$date" => "date",
                "$numberLong" => "long",
                "$numberInt" => "integer",
                "$numberDouble" => "double",
                "$numberDecimal" | "$number" => "decimal",
                "$binary" => "binary",
                "$uuid" => "uuid",
                "$timestamp" => "timestamp",
                "$regularExpression" => "regex",
                "$minKey" => "minKey",
                "$maxKey" => "maxKey",
                "$symbol" => "symbol",
                "$code" => "code",
                _ => "document",
            },
            _ => "document",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fields_are_counted_once_per_document_and_types_per_value() {
        let schema = describe(&[
            json!({"_id": {"$oid": "x"}, "a": {"b": 1}, "items": [{"sku": "x"}, {"sku": 5}]}),
            json!({"_id": {"$oid": "y"}, "z": null, "a": {"b": "t", "c": 1.5}}),
        ]);
        let rows: Vec<(&str, usize)> = schema
            .fields
            .iter()
            .map(|f| (f.path.as_str(), f.documents))
            .collect();
        assert_eq!(
            rows,
            [
                ("_id", 2),
                ("a", 2),
                ("a.b", 2),
                ("a.c", 1),
                ("items", 1),
                ("items[]", 1),
                ("items[].sku", 1),
                ("z", 1),
            ]
        );
        let sku = &schema.fields[6];
        assert_eq!(sku.types.iter().map(|t| t.1).sum::<usize>(), 2);
        assert_eq!(schema.fields[0].types, [("objectId".to_string(), 2)]);
        assert_eq!(schema.documents, 2);
    }

    #[test]
    fn documents_keyed_by_an_id_are_cut_and_say_so() {
        let wide: serde_json::Map<String, Value> = (0..MAX_PATHS + 1)
            .map(|i| (format!("k{i}"), json!(1)))
            .collect();
        let schema = describe(&[Value::Object(wide)]);
        assert!(schema.cut);
        assert_eq!(schema.fields.len(), MAX_PATHS);
        assert_eq!(describe(&[]), Schema::default());
    }
}
