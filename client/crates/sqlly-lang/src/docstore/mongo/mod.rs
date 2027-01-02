//! MongoDB shell statements, read into the database commands they stand for.
//!
//! The documented method calls are parsed, never evaluated: there is no
//! JavaScript here, so variables, callbacks and expressions are refused with
//! the place they start. [`command_effect`] then judges the command itself,
//! so a method and the same thing said through `db.runCommand` are treated
//! alike.

pub mod build;
mod effect;
mod methods;
pub mod plan;
mod value;

use serde_json::{Map, Value, json};

pub use effect::{Extent, command_effect, extent, pipeline_effect};
pub use value::{parse_value, to_shell};

use value::Reader;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MongoError {
    /// Byte offset in the text that was parsed.
    pub offset: usize,
    pub message: String,
}

/// How a command's reply becomes documents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    /// A cursor's documents.
    Cursor,
    /// A cursor that holds one `{n}`, or nothing for zero.
    Count,
    /// The whole reply is one document.
    Reply,
    /// One field of the reply: a list gives a document per element.
    Field(&'static str),
    /// What `distinct` found: a document per value, with the value under the
    /// field that was asked for.
    Distinct,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Command {
    /// The database it runs in, when the statement names one itself.
    pub database: Option<String>,
    /// The command document in extended JSON, its name first.
    pub body: Map<String, Value>,
    pub shape: Shape,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    /// `use shop`
    Use(String),
    Run(Command),
}

/// Whether a command only reads.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandEffect {
    Read,
    /// Holds the command, stage or operator that is not a known read.
    Write(String),
}

/// Read one statement. `database` is the one it would run in; only
/// `renameCollection` needs it, to name the collection in full.
pub fn parse(text: &str, database: Option<&str>) -> Result<Statement, MongoError> {
    let mut reader = Reader::new(text);
    let statement = parse_statement(&mut reader, database)?;
    reader.eat(';');
    if reader.peek().is_some() {
        return reader.error("there is more text after the statement");
    }
    Ok(statement)
}

fn parse_statement(
    reader: &mut Reader<'_>,
    database: Option<&str>,
) -> Result<Statement, MongoError> {
    let start = {
        reader.peek();
        reader.at
    };
    match reader.word() {
        Some("db") => {}
        Some("use") => {
            let rest = reader.text[reader.at..].trim();
            let name = rest.trim_end_matches(';').trim();
            if name.is_empty() || name.contains(char::is_whitespace) {
                return reader.error("use needs one database name");
            }
            // Also what is left of a comment, which would name a database
            // that does not exist.
            if name.contains(['/', '\\', '.', '"', '\0']) {
                return reader.error("a database name has no / \\ . or quote in it");
            }
            reader.at = reader.text.len();
            return Ok(Statement::Use(name.to_string()));
        }
        Some("show") => {
            let command = match reader.word() {
                Some("dbs" | "databases") => Command {
                    database: Some("admin".to_string()),
                    body: object(json!({"listDatabases": 1})),
                    shape: Shape::Field("databases"),
                },
                Some("collections" | "tables") => Command {
                    database: None,
                    body: object(json!({
                        "listCollections": 1, "nameOnly": true, "authorizedCollections": true
                    })),
                    shape: Shape::Cursor,
                },
                Some("users") => Command {
                    database: None,
                    body: object(json!({"usersInfo": 1})),
                    shape: Shape::Field("users"),
                },
                _ => {
                    return reader.error("SQLly knows show dbs, show collections and show users");
                }
            };
            return Ok(Statement::Run(command));
        }
        _ => {
            reader.at = start;
            return reader.error(
                "a statement starts with db, use or show; SQLly runs shell methods, not JavaScript",
            );
        }
    }

    let mut target = Target {
        database: None,
        collection: None,
        current: database.map(str::to_string),
    };
    let mut path: Vec<String> = Vec::new();
    // Up to the first call that is not `getSiblingDB` or `getCollection`.
    let (method, arguments) = loop {
        if reader.eat('[') {
            path.push(reader.string()?);
            reader.expect(']')?;
            continue;
        }
        if !reader.eat('.') {
            return reader.error(match path.is_empty() {
                true => "expected a method after db",
                false => "expected a method call, such as .find({})",
            });
        }
        let at = reader.at;
        let Some(name) = reader.word() else {
            return reader.error("expected a name after the dot");
        };
        if reader.peek() != Some('(') {
            path.push(name.to_string());
            continue;
        }
        let arguments = reader.arguments()?;
        let one_name = || match arguments.as_slice() {
            [Value::String(name)] if !name.is_empty() => Some(name.clone()),
            _ => None,
        };
        match name {
            "getSiblingDB" if path.is_empty() && target.collection.is_none() => match one_name() {
                Some(name) => {
                    target.current = Some(name.clone());
                    target.database = Some(name);
                }
                None => return reader.error("getSiblingDB needs a database name"),
            },
            "getCollection" if path.is_empty() && target.collection.is_none() => match one_name() {
                Some(name) => target.collection = Some(name),
                None => return reader.error("getCollection needs a collection name"),
            },
            _ => {
                if !path.is_empty() {
                    // `db.getCollection("a").b` is the collection `a.b`.
                    let mut parts: Vec<String> = target.collection.take().into_iter().collect();
                    parts.append(&mut path);
                    target.collection = Some(parts.join("."));
                }
                break (Call { name, at }, arguments);
            }
        }
    };

    let mut plan = methods::first(&target, method, arguments)?;
    while reader.eat('.') {
        let at = reader.at;
        let Some(name) = reader.word() else {
            return reader.error("expected a name after the dot");
        };
        let arguments = reader.arguments()?;
        methods::chained(&mut plan, Call { name, at }, arguments)?;
    }
    plan.finish(reader).map(Statement::Run)
}

/// What a method is called on.
struct Target {
    /// Set by `getSiblingDB`.
    database: Option<String>,
    collection: Option<String>,
    /// The database it runs in, where known.
    current: Option<String>,
}

struct Call<'a> {
    name: &'a str,
    at: usize,
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// A statement of a script and its byte range there.
pub type Ranged = ((usize, usize), Statement);

/// Every statement of a script, each with its range in `text`. An error's
/// offset counts from the start of `text`.
pub fn parse_script(text: &str) -> Result<Vec<Ranged>, MongoError> {
    super::statement_spans(crate::sqlmodel::DatabaseType::MongoDb, text)
        .into_iter()
        .map(|(start, end)| {
            parse(&text[start..end], None)
                .map(|statement| ((start, end), statement))
                .map_err(|error| MongoError {
                    offset: start + error.offset,
                    ..error
                })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str) -> Command {
        match parse(text, Some("shop")) {
            Ok(Statement::Run(command)) => command,
            other => panic!("{text}: {other:?}"),
        }
    }

    fn body(text: &str) -> Value {
        Value::Object(run(text).body)
    }

    fn message(text: &str) -> String {
        match parse(text, Some("shop")) {
            Err(error) => error.message,
            Ok(other) => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn find_and_its_cursor_methods() {
        assert_eq!(
            body(
                "db.orders.find({total: {$gt: 5}}, {total: 1})\n .sort({b: -1, a: 1}).skip(2).limit(10).pretty();"
            ),
            json!({
                "find": "orders", "filter": {"total": {"$gt": 5}}, "projection": {"total": 1},
                "sort": {"b": -1, "a": 1}, "skip": 2, "limit": 10
            })
        );
        // Sorting by b first is another order than by a first.
        let sort = run("db.o.find().sort({b: 1, a: 1})").body["sort"].to_string();
        assert_eq!(sort, r#"{"b":1,"a":1}"#);
        assert_eq!(
            body("db.a.b.findOne({x: 1})"),
            json!({"find": "a.b", "filter": {"x": 1}, "limit": 1, "singleBatch": true})
        );
        assert_eq!(
            body("db[\"we ird\"].find().limit(-3)"),
            json!({"find": "we ird", "filter": {}, "limit": 3, "singleBatch": true})
        );
        assert_eq!(
            body("db.o.find({a: 1}).count()"),
            json!({"count": "o", "query": {"a": 1}})
        );
    }

    #[test]
    fn a_database_or_collection_can_be_named_by_a_call() {
        let command = run("db.getSiblingDB('other').getCollection('x.y').find()");
        assert_eq!(command.database.as_deref(), Some("other"));
        assert_eq!(command.body["find"], "x.y");
        assert_eq!(run("db.getCollection('a').b.find()").body["find"], "a.b");
        // A collection may be called like a method of db.
        assert_eq!(run("db.stats.find()").body["find"], "stats");
        assert_eq!(body("db.stats()"), json!({"dbStats": 1}));
    }

    #[test]
    fn aggregate_counts_and_distinct() {
        assert_eq!(
            body("db.o.aggregate([{$match: {a: 1}}, {$limit: 5}], {allowDiskUse: true})"),
            json!({
                "aggregate": "o", "pipeline": [{"$match": {"a": 1}}, {"$limit": 5}],
                "cursor": {}, "allowDiskUse": true
            })
        );
        assert_eq!(
            body("db.aggregate([{$currentOp: {}}])")["aggregate"],
            json!(1)
        );
        let count = run("db.o.countDocuments({a: 1})");
        assert_eq!(count.shape, Shape::Count);
        assert_eq!(count.body["pipeline"][0], json!({"$match": {"a": 1}}));
        let distinct = run("db.o.distinct('city', {a: 1})");
        assert_eq!(distinct.shape, Shape::Distinct);
        assert_eq!(
            Value::Object(distinct.body),
            json!({"distinct": "o", "key": "city", "query": {"a": 1}})
        );
    }

    #[test]
    fn writes_become_their_commands() {
        assert_eq!(
            body("db.o.updateMany({a: 1}, {$set: {b: 2}}, {upsert: true})"),
            json!({"update": "o", "updates": [
                {"q": {"a": 1}, "u": {"$set": {"b": 2}}, "multi": true, "upsert": true}
            ]})
        );
        assert_eq!(
            body("db.o.deleteOne({_id: ObjectId('65aabbccddeeff0011223344')})"),
            json!({"delete": "o", "deletes": [
                {"q": {"_id": {"$oid": "65aabbccddeeff0011223344"}}, "limit": 1}
            ]})
        );
        assert_eq!(
            body("db.o.insertMany([{a: 1}, {a: 2}], {ordered: false})"),
            json!({"insert": "o", "documents": [{"a": 1}, {"a": 2}], "ordered": false})
        );
        assert_eq!(
            body(
                "db.o.findOneAndUpdate({a: 1}, {$inc: {n: 1}}, {returnDocument: 'after', sort: {b: 1}})"
            ),
            json!({
                "findAndModify": "o", "query": {"a": 1}, "update": {"$inc": {"n": 1}},
                "new": true, "sort": {"b": 1}
            })
        );
        assert_eq!(
            body("db.o.createIndex({a: 1, 'b.c': -1}, {unique: true})"),
            json!({"createIndexes": "o", "indexes": [
                {"key": {"a": 1, "b.c": -1}, "name": "a_1_b.c_-1", "unique": true}
            ]})
        );
        let rename = run("db.o.renameCollection('p')");
        assert_eq!(rename.database.as_deref(), Some("admin"));
        assert_eq!(rename.body["renameCollection"], "shop.o");
        assert_eq!(rename.body["to"], "shop.p");
        assert!(parse("db.o.renameCollection('p')", None).is_err());
    }

    /// The shell refuses these too: each would do far more than it reads.
    #[test]
    fn slips_that_would_replace_or_delete_everything_are_refused() {
        assert!(message("db.o.updateOne({a: 1}, {b: 2})").contains("replaceOne"));
        assert!(message("db.o.updateOne({a: 1}, {})").contains("replaceOne"));
        assert!(message("db.o.replaceOne({a: 1}, {$set: {b: 2}})").contains("updateOne"));
        assert!(message("db.o.deleteMany()").contains("filter"));
        assert!(message("db.o.updateMany({a: 1})").contains("change"));
    }

    #[test]
    fn explain_wraps_the_command_wherever_it_stands() {
        let inner = json!({"find": "o", "filter": {"a": 1}});
        for text in [
            "db.o.find({a: 1}).explain('executionStats')",
            "db.o.explain('executionStats').find({a: 1})",
        ] {
            let command = run(text);
            assert_eq!(command.shape, Shape::Reply);
            assert_eq!(
                Value::Object(command.body),
                json!({"explain": inner, "verbosity": "executionStats"}),
                "{text}"
            );
        }
    }

    #[test]
    fn what_needs_javascript_says_so() {
        assert!(message("db.o.find().forEach(printjson)").contains("JavaScript"));
        assert!(message("var x = 1").contains("not JavaScript"));
        assert!(message("db.o.bulkWrite([])").contains("runCommand"));
        assert!(message("db.o.frobnicate()").contains("frobnicate"));
        assert!(message("db.o.find() db.o.drop()").contains("more text"));
        assert!(message("db.o").contains("method call"));
        let error = parse("db.o.find({a: foo})", None).unwrap_err();
        assert_eq!(&"db.o.find({a: foo})"[error.offset..], "foo})");
    }

    #[test]
    fn a_script_reports_where_it_broke() {
        let text = "use shop\ndb.o.find()\ndb.o.find({a: })";
        let error = parse_script(text).unwrap_err();
        assert_eq!(&text[error.offset..], "})");
        let good = parse_script("use shop; show collections\nshow dbs").unwrap();
        assert_eq!(good[0].1, Statement::Use("shop".into()));
        assert_eq!(good.len(), 3);
        for text in ["use/*x*/shop", "use \"shop\"", "use a.b"] {
            assert!(parse(text, None).is_err(), "{text}");
        }
    }
}
