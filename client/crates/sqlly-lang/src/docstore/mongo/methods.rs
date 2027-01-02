//! The shell methods SQLly knows, and the command each one is.

use serde_json::{Map, Value, json};

use super::value::{number, whole_number};
use super::{Call, Command, MongoError, Reader, Shape, Target, object};

/// A command under construction, while the calls after it are read.
pub(super) struct Plan {
    database: Option<String>,
    /// `None` after `db.c.explain()`, until the method it explains.
    body: Option<Map<String, Value>>,
    shape: Shape,
    kind: Kind,
    explain: Option<String>,
    /// For `db.c.explain()`.
    target: Option<Target>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Find,
    Aggregate,
    Other,
}

impl Plan {
    pub fn finish(self, reader: &Reader<'_>) -> Result<Command, MongoError> {
        let Some(body) = self.body else {
            return reader.error("explain() needs the method it explains, such as .find({})");
        };
        Ok(match self.explain {
            None => Command {
                database: self.database,
                body,
                shape: self.shape,
            },
            Some(verbosity) => Command {
                database: self.database,
                body: object(json!({"explain": body, "verbosity": verbosity})),
                shape: Shape::Reply,
            },
        })
    }
}

type Built = Result<(Map<String, Value>, Shape, Kind), String>;

/// The method called on `db` or on a collection.
pub(super) fn first(
    target: &Target,
    call: Call<'_>,
    arguments: Vec<Value>,
) -> Result<Plan, MongoError> {
    let mut database = target.database.clone();
    if call.name == "explain" && target.collection.is_some() {
        return Ok(Plan {
            database,
            body: None,
            shape: Shape::Reply,
            kind: Kind::Other,
            explain: Some(at(&call, verbosity(&arguments))?),
            target: Some(Target {
                database: target.database.clone(),
                collection: target.collection.clone(),
                current: target.current.clone(),
            }),
        });
    }
    let built = match &target.collection {
        Some(name) => {
            if call.name == "renameCollection" {
                database = Some("admin".to_string());
            }
            on_collection(name, target.current.as_deref(), call.name, arguments)
        }
        None => {
            if matches!(call.name, "adminCommand" | "currentOp") {
                database = Some("admin".to_string());
            }
            on_database(call.name, arguments)
        }
    };
    let (body, shape, kind) = at(&call, built)?;
    Ok(Plan {
        database,
        body: Some(body),
        shape,
        kind,
        explain: None,
        target: None,
    })
}

/// A method called on the result of the one before.
pub(super) fn chained(
    plan: &mut Plan,
    call: Call<'_>,
    arguments: Vec<Value>,
) -> Result<(), MongoError> {
    if let Some(target) = plan.target.take() {
        let explain = plan.explain.take();
        *plan = first(&target, call, arguments)?;
        plan.explain = explain;
        return Ok(());
    }
    let result = on_result(plan, call.name, arguments);
    at(&call, result)
}

/// Point an error at the method's name.
fn at<T>(call: &Call<'_>, result: Result<T, String>) -> Result<T, MongoError> {
    result.map_err(|message| MongoError {
        offset: call.at,
        message,
    })
}

fn verbosity(arguments: &[Value]) -> Result<String, String> {
    match arguments {
        [] | [Value::Bool(false)] => Ok("queryPlanner".to_string()),
        [Value::Bool(true)] => Ok("allPlansExecution".to_string()),
        [Value::String(mode)]
            if matches!(
                mode.as_str(),
                "queryPlanner" | "executionStats" | "allPlansExecution"
            ) =>
        {
            Ok(mode.clone())
        }
        _ => Err("explain takes queryPlanner, executionStats or allPlansExecution".to_string()),
    }
}

/// Arguments taken one by one, with the type each must have.
struct Arguments<'a> {
    method: &'a str,
    rest: std::vec::IntoIter<Value>,
}

impl Arguments<'_> {
    fn document(&mut self, what: &str) -> Result<Option<Map<String, Value>>, String> {
        match self.rest.next() {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Object(map)) => Ok(Some(map)),
            Some(_) => Err(format!("{} takes a document as its {what}", self.method)),
        }
    }

    fn required(&mut self, what: &str) -> Result<Map<String, Value>, String> {
        self.document(what)?
            .ok_or_else(|| format!("{} needs a {what}", self.method))
    }

    fn list(&mut self, what: &str) -> Result<Vec<Value>, String> {
        match self.rest.next() {
            Some(Value::Array(items)) => Ok(items),
            _ => Err(format!("{} needs a list of {what}", self.method)),
        }
    }

    fn text(&mut self, what: &str) -> Result<String, String> {
        match self.rest.next() {
            Some(Value::String(text)) if !text.is_empty() => Ok(text),
            _ => Err(format!("{} needs a {what}", self.method)),
        }
    }

    fn end(&mut self) -> Result<(), String> {
        match self.rest.next() {
            None => Ok(()),
            Some(_) => Err(format!("{} has more arguments than it takes", self.method)),
        }
    }

    /// The options document, whose fields go into the command under the same
    /// name. One the method does not have is refused, not dropped.
    fn options(&mut self, known: &[&str]) -> Result<Map<String, Value>, String> {
        let options = self.document("options")?.unwrap_or_default();
        self.end()?;
        match options.keys().find(|key| !known.contains(&key.as_str())) {
            Some(unknown) => Err(format!(
                "{} has no option \"{unknown}\" that SQLly knows",
                self.method
            )),
            None => Ok(options),
        }
    }
}

/// Every key an operator, as in `{$set: …}`.
fn all_operators(document: &Map<String, Value>) -> bool {
    !document.is_empty() && document.keys().all(|key| key.starts_with('$'))
}

fn change(arguments: &mut Arguments<'_>) -> Result<Value, String> {
    match arguments.rest.next() {
        Some(Value::Object(map)) if all_operators(&map) => Ok(Value::Object(map)),
        Some(Value::Array(stages)) if !stages.is_empty() => Ok(Value::Array(stages)),
        Some(_) => Err(format!(
            "{} needs operators such as $set; use replaceOne to replace the whole document",
            arguments.method
        )),
        None => Err(format!("{} needs a change", arguments.method)),
    }
}

fn replacement(arguments: &mut Arguments<'_>) -> Result<Value, String> {
    let document = arguments.required("document")?;
    if document.keys().any(|key| key.starts_with('$')) {
        return Err(format!(
            "{} takes a whole document; use updateOne for operators such as $set",
            arguments.method
        ));
    }
    Ok(Value::Object(document))
}

const FIND_OPTIONS: [&str; 16] = [
    "sort",
    "limit",
    "skip",
    "projection",
    "hint",
    "comment",
    "maxTimeMS",
    "batchSize",
    "collation",
    "min",
    "max",
    "allowDiskUse",
    "returnKey",
    "showRecordId",
    "allowPartialResults",
    "readConcern",
];

fn on_collection(
    collection: &str,
    database: Option<&str>,
    method: &str,
    arguments: Vec<Value>,
) -> Built {
    let mut args = Arguments {
        method,
        rest: arguments.into_iter(),
    };
    let plain = |body: Value, shape| Ok((object(body), shape, Kind::Other));
    match method {
        "find" | "findOne" => {
            let filter = args.document("filter")?.unwrap_or_default();
            let projection = args.document("projection")?;
            let options = args.options(&FIND_OPTIONS)?;
            let mut body = object(json!({"find": collection, "filter": filter}));
            if let Some(projection) = projection.filter(|p| !p.is_empty()) {
                body.insert("projection".to_string(), Value::Object(projection));
            }
            body.extend(options);
            if method == "findOne" {
                body.insert("limit".to_string(), Value::from(1));
                body.insert("singleBatch".to_string(), Value::Bool(true));
                return Ok((body, Shape::Cursor, Kind::Other));
            }
            Ok((body, Shape::Cursor, Kind::Find))
        }
        "aggregate" => aggregate(Value::from(collection), args),
        "countDocuments" => {
            let filter = args.document("filter")?.unwrap_or_default();
            let mut options =
                args.options(&["limit", "skip", "hint", "maxTimeMS", "collation", "comment"])?;
            let mut pipeline = vec![json!({"$match": filter})];
            for stage in ["skip", "limit"] {
                if let Some(value) = options.shift_remove(stage) {
                    let mut document = Map::new();
                    document.insert(format!("${stage}"), value);
                    pipeline.push(Value::Object(document));
                }
            }
            pipeline.push(json!({"$group": {"_id": null, "n": {"$sum": 1}}}));
            pipeline.push(json!({"$project": {"_id": 0, "n": 1}}));
            let mut body =
                object(json!({"aggregate": collection, "pipeline": pipeline, "cursor": {}}));
            body.extend(options);
            Ok((body, Shape::Count, Kind::Other))
        }
        "count" => {
            let query = args.document("filter")?.unwrap_or_default();
            let options =
                args.options(&["limit", "skip", "hint", "maxTimeMS", "collation", "comment"])?;
            let mut body = object(json!({"count": collection, "query": query}));
            body.extend(options);
            Ok((body, Shape::Field("n"), Kind::Other))
        }
        "estimatedDocumentCount" => {
            args.options(&[])?;
            plain(json!({"count": collection}), Shape::Field("n"))
        }
        "distinct" => {
            let key = args.text("field name")?;
            let query = args.document("filter")?.unwrap_or_default();
            let options = args.options(&["maxTimeMS", "collation", "comment", "hint"])?;
            let mut body = object(json!({"distinct": collection, "key": key, "query": query}));
            body.extend(options);
            Ok((body, Shape::Distinct, Kind::Other))
        }
        "getIndexes" | "getIndices" => {
            args.end()?;
            plain(json!({"listIndexes": collection}), Shape::Cursor)
        }
        "stats" => {
            args.options(&[])?;
            plain(
                json!({
                    "aggregate": collection,
                    "pipeline": [{"$collStats": {"storageStats": {}}}],
                    "cursor": {}
                }),
                Shape::Cursor,
            )
        }
        "insertOne" => {
            let document = args.required("document")?;
            let options = args.options(&["writeConcern", "comment"])?;
            let mut body = object(json!({"insert": collection, "documents": [document]}));
            body.extend(options);
            Ok((body, Shape::Reply, Kind::Other))
        }
        "insertMany" => {
            let documents = args.list("documents")?;
            if documents.is_empty() || !documents.iter().all(Value::is_object) {
                return Err("insertMany needs a list of documents".to_string());
            }
            let options = args.options(&["ordered", "writeConcern", "comment"])?;
            let mut body = object(json!({"insert": collection, "documents": documents}));
            body.extend(options);
            Ok((body, Shape::Reply, Kind::Other))
        }
        "updateOne" | "updateMany" | "replaceOne" => {
            let filter = args.required("filter")?;
            let update = if method == "replaceOne" {
                replacement(&mut args)?
            } else {
                change(&mut args)?
            };
            let mut options = args.options(&[
                "upsert",
                "arrayFilters",
                "collation",
                "hint",
                "writeConcern",
                "comment",
            ])?;
            let mut one =
                object(json!({"q": filter, "u": update, "multi": method == "updateMany"}));
            for key in ["upsert", "arrayFilters", "collation", "hint"] {
                if let Some(value) = options.shift_remove(key) {
                    one.insert(key.to_string(), value);
                }
            }
            let mut body = object(json!({"update": collection, "updates": [one]}));
            body.extend(options);
            Ok((body, Shape::Reply, Kind::Other))
        }
        "deleteOne" | "deleteMany" => {
            let filter = args.required("filter")?;
            let mut options = args.options(&["collation", "hint", "writeConcern", "comment"])?;
            let limit = i32::from(method == "deleteOne");
            let mut one = object(json!({"q": filter, "limit": limit}));
            for key in ["collation", "hint"] {
                if let Some(value) = options.shift_remove(key) {
                    one.insert(key.to_string(), value);
                }
            }
            let mut body = object(json!({"delete": collection, "deletes": [one]}));
            body.extend(options);
            Ok((body, Shape::Reply, Kind::Other))
        }
        "findOneAndUpdate" | "findOneAndReplace" | "findOneAndDelete" => {
            let filter = args.required("filter")?;
            let mut body = object(json!({"findAndModify": collection, "query": filter}));
            match method {
                "findOneAndDelete" => {
                    body.insert("remove".to_string(), Value::Bool(true));
                }
                "findOneAndReplace" => {
                    body.insert("update".to_string(), replacement(&mut args)?);
                }
                _ => {
                    body.insert("update".to_string(), change(&mut args)?);
                }
            }
            let options = args.options(&[
                "sort",
                "projection",
                "upsert",
                "returnDocument",
                "returnNewDocument",
                "arrayFilters",
                "collation",
                "hint",
                "maxTimeMS",
                "writeConcern",
                "comment",
            ])?;
            for (key, value) in options {
                match (key.as_str(), &value) {
                    ("returnDocument", Value::String(which)) if which == "after" => {
                        body.insert("new".to_string(), Value::Bool(true));
                    }
                    ("returnDocument", Value::String(which)) if which == "before" => {}
                    ("returnNewDocument", Value::Bool(new)) => {
                        body.insert("new".to_string(), Value::Bool(*new));
                    }
                    ("returnDocument" | "returnNewDocument", _) => {
                        return Err("returnDocument is \"before\" or \"after\"".to_string());
                    }
                    ("projection", _) => {
                        body.insert("fields".to_string(), value);
                    }
                    _ => {
                        body.insert(key, value);
                    }
                }
            }
            Ok((body, Shape::Field("value"), Kind::Other))
        }
        "createIndex" => {
            let keys = args.required("key document")?;
            let options = args.document("options")?.unwrap_or_default();
            args.end()?;
            let index = index(keys, options)?;
            plain(
                json!({"createIndexes": collection, "indexes": [index]}),
                Shape::Reply,
            )
        }
        "createIndexes" => {
            let mut indexes = Vec::new();
            for keys in args.list("key documents")? {
                match keys {
                    Value::Object(keys) => indexes.push(index(keys, Map::new())?),
                    _ => return Err("createIndexes needs a list of key documents".to_string()),
                }
            }
            args.end()?;
            plain(
                json!({"createIndexes": collection, "indexes": indexes}),
                Shape::Reply,
            )
        }
        "dropIndex" => {
            let index = match args.rest.next() {
                Some(name @ Value::String(_)) if name != "*" => name,
                Some(keys @ Value::Object(_)) => keys,
                _ => return Err("dropIndex needs an index name or its key document".to_string()),
            };
            args.end()?;
            plain(
                json!({"dropIndexes": collection, "index": index}),
                Shape::Reply,
            )
        }
        "dropIndexes" => {
            let index = args.rest.next().unwrap_or_else(|| Value::from("*"));
            args.end()?;
            plain(
                json!({"dropIndexes": collection, "index": index}),
                Shape::Reply,
            )
        }
        "hideIndex" | "unhideIndex" => {
            let mut index = Map::new();
            match args.rest.next() {
                Some(name @ Value::String(_)) => index.insert("name".to_string(), name),
                Some(keys @ Value::Object(_)) => index.insert("keyPattern".to_string(), keys),
                _ => return Err(format!("{method} needs an index name or its key document")),
            };
            args.end()?;
            index.insert("hidden".to_string(), Value::Bool(method == "hideIndex"));
            plain(json!({"collMod": collection, "index": index}), Shape::Reply)
        }
        "drop" => {
            args.end()?;
            plain(json!({"drop": collection}), Shape::Reply)
        }
        "renameCollection" => {
            let to = args.text("new name")?;
            let drop_target = match args.rest.next() {
                None => false,
                Some(Value::Bool(drop)) => drop,
                Some(_) => return Err("the second argument is true or false".to_string()),
            };
            args.end()?;
            let Some(database) = database else {
                return Err("renameCollection needs a database; run use first".to_string());
            };
            plain(
                json!({
                    "renameCollection": format!("{database}.{collection}"),
                    "to": format!("{database}.{to}"),
                    "dropTarget": drop_target
                }),
                Shape::Reply,
            )
        }
        "bulkWrite" | "mapReduce" | "insert" | "update" | "remove" | "save" | "findAndModify"
        | "watch" => Err(format!(
            "SQLly does not run {method}; use the single-purpose methods or db.runCommand({{…}})"
        )),
        _ => Err(unknown(method, "a collection")),
    }
}

fn unknown(method: &str, on: &str) -> String {
    format!(
        "SQLly does not know the method {method} on {on}; db.runCommand({{…}}) runs any command"
    )
}

fn aggregate(target: Value, mut args: Arguments<'_>) -> Built {
    let pipeline = args.list("stages")?;
    if let Some(bad) = pipeline
        .iter()
        .position(|stage| !stage.as_object().is_some_and(|s| s.len() == 1))
    {
        return Err(format!("stage {} is not one {{$stage: …}}", bad + 1));
    }
    let options = args.options(&[
        "allowDiskUse",
        "maxTimeMS",
        "collation",
        "hint",
        "comment",
        "let",
        "cursor",
        "bypassDocumentValidation",
        "readConcern",
        "writeConcern",
    ])?;
    let mut body = object(json!({"aggregate": target, "pipeline": pipeline, "cursor": {}}));
    body.extend(options);
    Ok((body, Shape::Cursor, Kind::Aggregate))
}

fn index(keys: Map<String, Value>, options: Map<String, Value>) -> Result<Value, String> {
    if keys.is_empty() {
        return Err("an index needs at least one field".to_string());
    }
    let name: Vec<String> = keys
        .iter()
        .map(|(field, kind)| match kind {
            Value::String(kind) => format!("{field}_{kind}"),
            kind => match number(kind) {
                Some(n) => format!("{field}_{n}"),
                None => format!("{field}_{kind}"),
            },
        })
        .collect();
    let mut index = object(json!({"key": keys, "name": name.join("_")}));
    index.extend(options);
    Ok(Value::Object(index))
}

fn on_database(method: &str, arguments: Vec<Value>) -> Built {
    let mut args = Arguments {
        method,
        rest: arguments.into_iter(),
    };
    let plain = |body: Value, shape| Ok((object(body), shape, Kind::Other));
    match method {
        "runCommand" | "adminCommand" => {
            let body = match args.rest.next() {
                Some(Value::Object(body)) if !body.is_empty() => body,
                Some(Value::String(name)) if !name.is_empty() => {
                    let mut body = Map::new();
                    body.insert(name, Value::from(1));
                    body
                }
                _ => return Err(format!("{method} needs a command document")),
            };
            args.end()?;
            let cursor = body.keys().next().is_some_and(|name| {
                matches!(
                    name.as_str(),
                    "find" | "aggregate" | "listCollections" | "listIndexes"
                )
            });
            let shape = if cursor { Shape::Cursor } else { Shape::Reply };
            Ok((body, shape, Kind::Other))
        }
        "aggregate" => aggregate(Value::from(1), args),
        "getCollectionNames" | "getCollectionInfos" => {
            let filter = args.document("filter")?.unwrap_or_default();
            args.end()?;
            plain(
                json!({
                    "listCollections": 1,
                    "filter": filter,
                    "nameOnly": method == "getCollectionNames",
                    "authorizedCollections": method == "getCollectionNames"
                }),
                Shape::Cursor,
            )
        }
        "stats" => {
            args.end()?;
            plain(json!({"dbStats": 1}), Shape::Reply)
        }
        "version" => {
            args.end()?;
            plain(json!({"buildInfo": 1}), Shape::Field("version"))
        }
        "serverStatus" | "hello" | "hostInfo" | "serverBuildInfo" => {
            args.end()?;
            let name = if method == "serverBuildInfo" {
                "buildInfo"
            } else {
                method
            };
            let mut body = Map::new();
            body.insert(name.to_string(), Value::from(1));
            Ok((body, Shape::Reply, Kind::Other))
        }
        "currentOp" => {
            let filter = args.document("filter")?.unwrap_or_default();
            args.end()?;
            let mut body = object(json!({"currentOp": 1}));
            body.extend(filter);
            Ok((body, Shape::Field("inprog"), Kind::Other))
        }
        "getUsers" => {
            args.end()?;
            plain(json!({"usersInfo": 1}), Shape::Field("users"))
        }
        "getRoles" => {
            args.end()?;
            plain(json!({"rolesInfo": 1}), Shape::Field("roles"))
        }
        "createCollection" => {
            let name = args.text("collection name")?;
            let options = args.document("options")?.unwrap_or_default();
            args.end()?;
            let mut body = object(json!({ "create": name }));
            body.extend(options);
            Ok((body, Shape::Reply, Kind::Other))
        }
        "createView" => {
            let name = args.text("view name")?;
            let source = args.text("collection name")?;
            let pipeline = args.list("stages")?;
            let options = args.options(&["collation"])?;
            let mut body = object(json!({"create": name, "viewOn": source, "pipeline": pipeline}));
            body.extend(options);
            Ok((body, Shape::Reply, Kind::Other))
        }
        "dropDatabase" => {
            args.end()?;
            plain(json!({"dropDatabase": 1}), Shape::Reply)
        }
        _ => Err(unknown(method, "db")),
    }
}

fn on_result(plan: &mut Plan, method: &str, arguments: Vec<Value>) -> Result<(), String> {
    let mut args = Arguments {
        method,
        rest: arguments.into_iter(),
    };
    if matches!(method, "toArray" | "pretty") {
        return args.end();
    }
    if method == "explain" {
        if plan.explain.is_some() {
            return Err("explain is given twice".to_string());
        }
        plan.explain = Some(verbosity(args.rest.as_slice())?);
        return Ok(());
    }
    if matches!(method, "forEach" | "map" | "next" | "hasNext" | "addOption") {
        return Err(format!(
            "{method} is JavaScript, which SQLly does not run; the documents are shown as rows"
        ));
    }
    let kind = plan.kind;
    let Some(body) = plan.body.as_mut().filter(|_| kind != Kind::Other) else {
        return Err(format!("{method} cannot follow this method"));
    };
    let option = match method {
        "maxTimeMS" | "comment" | "hint" | "collation" | "batchSize" | "allowDiskUse" => method,
        "sort" | "min" | "max" if kind == Kind::Find => method,
        "skip" | "limit" if kind == Kind::Find => {
            let value = args
                .rest
                .next()
                .as_ref()
                .and_then(whole_number)
                .and_then(|n| n.as_i64())
                .filter(|n| method == "limit" || *n >= 0)
                .ok_or_else(|| format!("{method} needs a whole number"))?;
            args.end()?;
            // A negative limit is the shell's "one batch and no more".
            if value < 0 {
                body.insert("singleBatch".to_string(), Value::Bool(true));
            }
            body.insert(method.to_string(), Value::from(value.unsigned_abs()));
            return Ok(());
        }
        "projection" | "project" if kind == Kind::Find => "projection",
        "count" | "size" if kind == Kind::Find => {
            args.end()?;
            let mut count = Map::new();
            count.insert(
                "count".to_string(),
                body.get("find").cloned().unwrap_or_default(),
            );
            count.insert(
                "query".to_string(),
                body.get("filter").cloned().unwrap_or_default(),
            );
            // The shell's count() ignores skip and limit; size() does not.
            for key in ["hint", "collation", "maxTimeMS", "limit", "skip"] {
                if let Some(value) = body.get(key)
                    && (method == "size" || !matches!(key, "limit" | "skip"))
                {
                    count.insert(key.to_string(), value.clone());
                }
            }
            plan.body = Some(count);
            plan.kind = Kind::Other;
            plan.shape = Shape::Field("n");
            return Ok(());
        }
        _ => return Err(unknown(method, "a cursor")),
    };
    let value = match args.rest.next() {
        Some(value) => value,
        None if option == "allowDiskUse" => Value::Bool(true),
        None => return Err(format!("{method} needs a value")),
    };
    args.end()?;
    if option == "batchSize" && kind == Kind::Aggregate {
        body.insert("cursor".to_string(), json!({ "batchSize": value }));
    } else {
        body.insert(option.to_string(), value);
    }
    Ok(())
}
