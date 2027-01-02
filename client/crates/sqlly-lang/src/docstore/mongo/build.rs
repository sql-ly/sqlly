//! Statements the Documents page writes for the user, as shell text: the one
//! shown is the one that runs.

use serde_json::{Map, Value, json};

use super::super::quoted;
use super::{Statement, parse, parse_value, to_shell};

fn collection(name: &str) -> String {
    format!("db.getCollection({})", quoted(name))
}

/// Read documents by a filter and sort typed by the user. Empty text is no
/// filter. Errors say which part does not parse.
pub fn find(name: &str, filter: &str, sort: &str, limit: usize) -> Result<String, String> {
    let filter = document(filter, "filter")?;
    let sort = document(sort, "sort")?;
    let mut text = format!("{}.find({})", collection(name), to_shell(&filter, false));
    if sort.as_object().is_some_and(|sort| !sort.is_empty()) {
        text.push_str(&format!(".sort({})", to_shell(&sort, false)));
    }
    text.push_str(&format!(".limit({limit})"));
    Ok(text)
}

fn document(text: &str, what: &str) -> Result<Value, String> {
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    match parse_value(text) {
        Ok(value @ Value::Object(_)) => Ok(value),
        Ok(_) => Err(format!("{what}: expected a document such as {{a: 1}}")),
        Err(error) => Err(format!("{what}: {}", error.message)),
    }
}

pub fn sample(name: &str, documents: usize) -> String {
    format!(
        "{}.aggregate([{{$sample: {{size: {documents}}}}}])",
        collection(name)
    )
}

pub fn indexes(name: &str) -> String {
    format!("{}.getIndexes()", collection(name))
}

pub fn index_use(name: &str) -> String {
    format!("{}.aggregate([{{$indexStats: {{}}}}])", collection(name))
}

pub fn create_index(name: &str, keys: &str, options: &str) -> Result<String, String> {
    let keys = document(keys, "fields")?;
    if keys.as_object().is_none_or(Map::is_empty) {
        return Err("fields: name at least one, such as {email: 1}".to_string());
    }
    let options = document(options, "options")?;
    let options = match options.as_object() {
        Some(map) if !map.is_empty() => format!(", {}", to_shell(&options, false)),
        _ => String::new(),
    };
    Ok(format!(
        "{}.createIndex({}{options})",
        collection(name),
        to_shell(&keys, false)
    ))
}

pub fn drop_index(name: &str, index: &str) -> String {
    format!("{}.dropIndex({})", collection(name), quoted(index))
}

/// `verbosity` as the server names it. The statement must be a find, an
/// aggregation, a count or a distinct.
pub fn explain(statement: &str, verbosity: &str) -> String {
    format!(
        "{}.explain({})",
        statement.trim().trim_end_matches(';').trim_end(),
        quoted(verbosity)
    )
}

/// One stage of the aggregation builder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stage {
    pub operator: String,
    /// The stage's value, as typed.
    pub body: String,
    pub enabled: bool,
}

/// The enabled stages up to and with number `upto`, as shell values. An
/// error carries the number of its stage.
pub fn pipeline(stages: &[Stage], upto: usize) -> Result<Vec<Value>, (usize, String)> {
    stages
        .iter()
        .enumerate()
        .take(upto.saturating_add(1))
        .filter(|(_, stage)| stage.enabled)
        .map(|(at, stage)| {
            let operator = stage.operator.trim();
            if !operator.starts_with('$') || operator.len() < 2 {
                return Err((at, "choose a stage such as $match".to_string()));
            }
            let value = parse_value(&stage.body).map_err(|error| (at, error.message))?;
            let mut map = Map::new();
            map.insert(operator.to_string(), value);
            Ok(Value::Object(map))
        })
        .collect()
}

/// `limit` caps the documents without being part of the user's pipeline.
pub fn aggregate(name: &str, pipeline: &[Value], limit: Option<usize>) -> String {
    let mut stages: Vec<Value> = pipeline.to_vec();
    if let Some(limit) = limit {
        stages.push(json!({ "$limit": limit }));
    }
    format!(
        "{}.aggregate({})",
        collection(name),
        to_shell(&Value::Array(stages), true)
    )
}

/// The stages of an `aggregate` statement, to take it into the builder.
pub fn stages_of(statement: &str) -> Option<(String, Vec<Stage>)> {
    let Statement::Run(command) = parse(statement, None).ok()? else {
        return None;
    };
    let name = command.body.get("aggregate")?.as_str()?.to_string();
    let stages = command
        .body
        .get("pipeline")?
        .as_array()?
        .iter()
        .filter_map(|stage| stage.as_object()?.iter().next())
        .map(|(operator, body)| Stage {
            operator: operator.clone(),
            body: to_shell(body, true),
            enabled: true,
        })
        .collect();
    Some((name, stages))
}

/// Matches the document only while it is exactly as it was read. The whole
/// document is compared by value, field order included, so a change of any
/// field since then matches nothing.
fn unchanged(original: &Map<String, Value>) -> Result<String, String> {
    let Some(id) = original.get("_id") else {
        return Err("the document has no _id, so it cannot be found again".to_string());
    };
    Ok(to_shell(
        &json!({"_id": id, "$expr": {"$eq": ["$$ROOT", {"$literal": original}]}}),
        true,
    ))
}

/// Strings compare byte for byte, whatever the collection's collation says:
/// one that ignores case would miss a change of case.
const EXACT: &str = "{collation: {locale: \"simple\"}}";

/// Replace one document, unless it changed since `original` was read. The
/// server's reply counts what matched: `n: 0` means that it changed or is
/// gone, and nothing was written.
pub fn replace(name: &str, original: &Value, edited: &Value) -> Result<String, String> {
    let (Some(original), Some(edited_map)) = (original.as_object(), edited.as_object()) else {
        return Err("a document is written as {field: value}".to_string());
    };
    let filter = unchanged(original)?;
    let same_id = |map: &Map<String, Value>| map.get("_id").map(|id| to_shell(id, false));
    if same_id(original) != same_id(edited_map) {
        return Err("the _id of a document cannot be changed".to_string());
    }
    Ok(format!(
        "{}.replaceOne({filter}, {}, {EXACT})",
        collection(name),
        to_shell(edited, true)
    ))
}

pub fn delete(name: &str, original: &Value) -> Result<String, String> {
    let original = original
        .as_object()
        .ok_or_else(|| "a document is written as {field: value}".to_string())?;
    Ok(format!(
        "{}.deleteOne({}, {EXACT})",
        collection(name),
        unchanged(original)?
    ))
}

pub fn insert(name: &str, document: &Value) -> Result<String, String> {
    if !document.is_object() {
        return Err("a document is written as {field: value}".to_string());
    }
    Ok(format!(
        "{}.insertOne({})",
        collection(name),
        to_shell(document, true)
    ))
}

#[cfg(test)]
mod tests {
    use super::super::{CommandEffect, command_effect};
    use super::*;

    fn body(text: &str) -> Map<String, Value> {
        match parse(text, Some("shop")) {
            Ok(Statement::Run(command)) => command.body,
            other => panic!("{text}: {other:?}"),
        }
    }

    const NAME: &str = "a\"); db.b.drop(); (\"";

    #[test]
    fn a_hostile_collection_name_stays_a_name() {
        for text in [
            find(NAME, "{a: 1}", "", 5).unwrap(),
            sample(NAME, 10),
            indexes(NAME),
            index_use(NAME),
            aggregate(NAME, &[], Some(5)),
            explain(&find(NAME, "", "{a: 1}", 5).unwrap(), "queryPlanner"),
        ] {
            assert_eq!(command_effect(&body(&text)), CommandEffect::Read, "{text}");
            assert!(body(&text).values().any(|v| v == NAME) || text.contains("explain"));
        }
        let text = drop_index(NAME, "x\"y");
        assert_eq!(body(&text)["index"], "x\"y");
    }

    #[test]
    fn text_that_is_not_one_document_is_refused() {
        assert!(find("a", "{x: 1}).drop(", "", 5).is_err());
        assert!(find("a", "", "1", 5).unwrap_err().starts_with("sort"));
        assert!(create_index("a", "{}", "").is_err());
        assert_eq!(
            body(&create_index("a", "{b: -1}", "{unique: true}").unwrap())["indexes"][0]["name"],
            "b_-1"
        );
    }

    #[test]
    fn a_preview_runs_the_enabled_stages_up_to_its_own() {
        let stage = |operator: &str, body: &str, enabled| Stage {
            operator: operator.to_string(),
            body: body.to_string(),
            enabled,
        };
        let stages = [
            stage("$match", "{a: 1}", true),
            stage("$sort", "{", false),
            stage("$limit", "3", true),
            stage("$group", "{_id: }", true),
        ];
        assert_eq!(
            pipeline(&stages, 2).unwrap(),
            [json!({"$match": {"a": 1}}), json!({"$limit": 3})]
        );
        assert_eq!(pipeline(&stages, 3).unwrap_err().0, 3);
        let text = aggregate("o", &pipeline(&stages, 2).unwrap(), Some(20));
        assert_eq!(
            body(&text)["pipeline"].as_array().unwrap().last(),
            Some(&json!({"$limit": 20}))
        );
        let (name, read) = stages_of(&text).unwrap();
        assert_eq!((name.as_str(), read.len()), ("o", 3));
        assert_eq!(pipeline(&read, 9).unwrap().len(), 3);
        assert_eq!(stages_of("db.o.find()"), None);
    }

    #[test]
    fn an_edit_matches_only_the_document_as_it_was_read() {
        let original = json!({"_id": {"$oid": "65aabbccddeeff0011223344"}, "a": "$b", "n": 1});
        let mut edited = original.clone();
        edited["n"] = json!(2);
        let update = body(&replace("o", &original, &edited).unwrap());
        let one = &update["updates"][0];
        assert_eq!(one["q"]["_id"], original["_id"]);
        assert_eq!(
            one["q"]["$expr"]["$eq"],
            json!(["$$ROOT", {"$literal": original}])
        );
        assert_eq!(one["u"], edited);
        assert_eq!(one["multi"], false);
        assert_eq!(one["collation"]["locale"], "simple");

        edited["_id"] = json!(5);
        assert!(replace("o", &original, &edited).is_err());
        assert!(replace("o", &json!({"a": 1}), &json!({"a": 2})).is_err());
        let delete = body(&delete("o", &original).unwrap());
        assert_eq!(delete["deletes"][0]["limit"], 1);
        assert!(delete["deletes"][0]["q"]["$expr"].is_object());
    }
}
