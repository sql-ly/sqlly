//! Documents to and from extended JSON, keeping every number's type: a
//! document that is read, shown and saved again must not change.

use mongodb::bson::{Bson, Document};
use serde_json::{Map, Value, json};

use crate::StoreError;

pub(super) fn to_document(map: Map<String, Value>) -> Result<Document, StoreError> {
    Document::try_from(map).map_err(|error| StoreError::Failed(error.to_string()))
}

pub(super) fn from_document(document: Document) -> Map<String, Value> {
    document
        .into_iter()
        .map(|(key, value)| (key, from_bson(value)))
        .collect()
}

/// Relaxed extended JSON, except that a 64-bit number small enough to be read
/// back as a 32-bit one says that it is not.
fn from_bson(value: Bson) -> Value {
    match value {
        Bson::Int64(n) if i32::try_from(n).is_ok() => json!({"$numberLong": n.to_string()}),
        Bson::Document(document) => Value::Object(from_document(document)),
        Bson::Array(items) => Value::Array(items.into_iter().map(from_bson).collect()),
        other => other.into_relaxed_extjson(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mongodb::bson::{
        Binary, DateTime, Regex, Timestamp, doc, oid::ObjectId, spec::BinarySubtype,
    };
    use sqlly_lang::docstore::mongo::{parse_value, to_shell};

    #[test]
    fn a_document_survives_the_editor_with_its_types() {
        let document = doc! {
            "_id": ObjectId::from_bytes([7; 12]),
            "int": 5i32,
            "long": 5i64,
            "big": 9_007_199_254_740_993i64,
            "double": 5.0,
            "nan": f64::INFINITY,
            "when": DateTime::from_millis(1_700_000_000_123),
            "old": DateTime::from_millis(-1),
            "bin": Binary { subtype: BinarySubtype::Generic, bytes: vec![0, 1, 2] },
            "re": Regex { pattern: "a/b".try_into().unwrap(), options: "i".try_into().unwrap() },
            "ts": Timestamp { time: 1, increment: 2 },
            "nested": { "list": [1i64, { "b": Bson::Null }, "text"] },
            "min": Bson::MinKey,
        };
        let text = to_shell(&Value::Object(from_document(document.clone())), true);
        let Value::Object(read) = parse_value(&text).unwrap() else {
            panic!("not a document: {text}");
        };
        assert_eq!(to_document(read).unwrap(), document, "{text}");
    }

    #[test]
    fn a_command_keeps_the_order_it_was_written_in() {
        let Value::Object(body) = parse_value("{find: 'a', sort: {b: 1, a: 1}}").unwrap() else {
            panic!("not a document");
        };
        let command = to_document(body).unwrap();
        assert_eq!(command.keys().next().unwrap(), "find");
        let sort: Vec<&String> = command.get_document("sort").unwrap().keys().collect();
        assert_eq!(sort, ["b", "a"]);
    }
}
