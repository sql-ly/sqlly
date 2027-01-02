//! Which commands only read. Everything not named here is a write: a
//! command, stage or operator of a newer server is refused on a read-only
//! connection until somebody has looked at it.

use serde_json::{Map, Value};

use super::CommandEffect;

const READ_COMMANDS: [&str; 34] = [
    "find",
    "aggregate",
    "count",
    "distinct",
    "explain",
    "listIndexes",
    "listCollections",
    "listDatabases",
    "listCommands",
    "listSearchIndexes",
    "dbStats",
    "dbstats",
    "collStats",
    "collstats",
    "dataSize",
    "hello",
    "isMaster",
    "ismaster",
    "ping",
    "buildInfo",
    "buildinfo",
    "serverStatus",
    "hostInfo",
    "connectionStatus",
    "connPoolStats",
    "getParameter",
    "getCmdLineOpts",
    "getLog",
    "currentOp",
    "lockInfo",
    "top",
    "usersInfo",
    "rolesInfo",
    "replSetGetStatus",
];

const READ_STAGES: [&str; 42] = [
    "$addFields",
    "$bucket",
    "$bucketAuto",
    "$collStats",
    "$count",
    "$currentOp",
    "$densify",
    "$documents",
    "$facet",
    "$fill",
    "$geoNear",
    "$graphLookup",
    "$group",
    "$indexStats",
    "$limit",
    "$listLocalSessions",
    "$listSampledQueries",
    "$listSearchIndexes",
    "$listSessions",
    "$lookup",
    "$match",
    "$planCacheStats",
    "$project",
    "$rankFusion",
    "$redact",
    "$replaceRoot",
    "$replaceWith",
    "$sample",
    "$scoreFusion",
    "$search",
    "$searchMeta",
    "$set",
    "$setWindowFields",
    "$shardedDataDistribution",
    "$skip",
    "$sort",
    "$sortByCount",
    "$unionWith",
    "$unset",
    "$unwind",
    "$vectorSearch",
    "$querySettings",
];

/// Operators that write, or run JavaScript on the server. A write wherever
/// they stand, however deep.
const NEVER_READS: [&str; 6] = [
    "$out",
    "$merge",
    "$where",
    "$function",
    "$accumulator",
    "$code",
];

pub fn command_effect(body: &Map<String, Value>) -> CommandEffect {
    match not_a_read(body) {
        Some(name) => CommandEffect::Write(name),
        None => CommandEffect::Read,
    }
}

/// [`command_effect`] of an aggregation pipeline.
pub fn pipeline_effect(pipeline: &[Value]) -> CommandEffect {
    let operator = pipeline.iter().find_map(operator);
    match operator.or_else(|| unknown_stage(pipeline)) {
        Some(name) => CommandEffect::Write(name),
        None => CommandEffect::Read,
    }
}

fn not_a_read(body: &Map<String, Value>) -> Option<String> {
    let Some((name, value)) = body.iter().next() else {
        return Some("an empty command".to_string());
    };
    if !READ_COMMANDS.contains(&name.as_str()) {
        return Some(name.clone());
    }
    if let Some(found) = body
        .iter()
        .find_map(|(key, value)| never_reads(key).or_else(|| operator(value)))
    {
        return Some(found);
    }
    match name.as_str() {
        "explain" => match value {
            Value::Object(inner) => not_a_read(inner),
            _ => Some("explain".to_string()),
        },
        "aggregate" => match body.get("pipeline") {
            Some(Value::Array(stages)) => unknown_stage(stages),
            _ => Some("aggregate".to_string()),
        },
        _ => None,
    }
}

fn never_reads(key: &str) -> Option<String> {
    NEVER_READS.contains(&key).then(|| key.to_string())
}

fn operator(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => map
            .iter()
            .find_map(|(key, value)| never_reads(key).or_else(|| operator(value))),
        Value::Array(items) => items.iter().find_map(operator),
        _ => None,
    }
}

/// The first stage not on the list, also in the pipelines inside stages.
fn unknown_stage(pipeline: &[Value]) -> Option<String> {
    pipeline.iter().find_map(|stage| {
        let Some(stage) = stage.as_object() else {
            return Some("a stage that is not a document".to_string());
        };
        stage.iter().find_map(|(name, spec)| {
            if !READ_STAGES.contains(&name.as_str()) {
                return Some(name.clone());
            }
            inner_pipelines(name, spec)
                .into_iter()
                .find_map(|inner| unknown_stage(inner))
        })
    })
}

fn inner_pipelines<'a>(stage: &str, spec: &'a Value) -> Vec<&'a Vec<Value>> {
    let lists = |value: Option<&'a Value>| -> Vec<&'a Vec<Value>> {
        value
            .and_then(Value::as_object)
            .map(|map| map.values().filter_map(Value::as_array).collect())
            .unwrap_or_default()
    };
    match stage {
        "$facet" => lists(Some(spec)),
        "$lookup" | "$unionWith" => spec
            .get("pipeline")
            .and_then(Value::as_array)
            .into_iter()
            .collect(),
        "$rankFusion" | "$scoreFusion" => {
            lists(spec.get("input").and_then(|input| input.get("pipelines")))
        }
        _ => Vec::new(),
    }
}

/// How much a write reaches, for the question asked before it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Extent {
    Insert,
    Update {
        filtered: bool,
    },
    Delete {
        filtered: bool,
    },
    /// Anything else that is not a known read.
    Unknown,
}

/// The extent of each change a command makes. Empty for a read.
pub fn extent(body: &Map<String, Value>) -> Vec<Extent> {
    if command_effect(body) == CommandEffect::Read {
        return Vec::new();
    }
    let filtered = |entry: &Value, key: &str| {
        entry
            .get(key)
            .and_then(Value::as_object)
            .is_some_and(|filter| !filter.is_empty())
    };
    let each = |key: &str, of: &dyn Fn(&Value) -> Extent| -> Vec<Extent> {
        match body.get(key).and_then(Value::as_array) {
            Some(entries) if !entries.is_empty() => entries.iter().map(of).collect(),
            _ => vec![Extent::Unknown],
        }
    };
    let name = body.keys().next().map(String::as_str).unwrap_or_default();
    match name {
        "insert" => vec![Extent::Insert],
        "update" => each("updates", &|entry| Extent::Update {
            filtered: filtered(entry, "q") || entry.get("multi") != Some(&Value::Bool(true)),
        }),
        "delete" => each("deletes", &|entry| Extent::Delete {
            filtered: filtered(entry, "q") || entry.get("limit").and_then(Value::as_i64) == Some(1),
        }),
        "findAndModify" | "findandmodify" => vec![if body.contains_key("remove") {
            Extent::Delete { filtered: true }
        } else {
            Extent::Update { filtered: true }
        }],
        "drop" | "dropDatabase" => vec![Extent::Delete { filtered: false }],
        _ => vec![Extent::Unknown],
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Statement, parse};
    use super::*;

    fn judged(text: &str) -> CommandEffect {
        match parse(text, Some("shop")) {
            Ok(Statement::Run(command)) => command_effect(&command.body),
            other => panic!("{text}: {other:?}"),
        }
    }

    #[test]
    fn ordinary_reads_read() {
        for text in [
            "db.o.find({a: {$gt: 1}, $expr: {$eq: ['$a', '$b']}}).sort({a: 1})",
            "db.o.findOne()",
            "db.o.countDocuments({a: 1})",
            "db.o.distinct('a')",
            "db.o.getIndexes()",
            "db.o.stats()",
            "db.o.aggregate([{$match: {a: 1}}, {$group: {_id: '$a', n: {$sum: 1}}}])",
            "db.o.aggregate([{$lookup: {from: 'p', pipeline: [{$limit: 1}], as: 'p'}}])",
            "db.o.find().explain('executionStats')",
            "db.runCommand({ping: 1})",
            "db.version()",
            "db.currentOp()",
            "show dbs",
        ] {
            assert_eq!(judged(text), CommandEffect::Read, "{text}");
        }
    }

    #[test]
    fn everything_else_writes_and_says_why() {
        for (text, name) in [
            ("db.o.aggregate([{$match: {}}, {$out: 'x'}])", "$out"),
            ("db.o.aggregate([{$merge: {into: 'x'}}])", "$merge"),
            (
                "db.o.aggregate([{$lookup: {from: 'p', as: 'p', pipeline: [{$out: 'x'}]}}])",
                "$out",
            ),
            (
                "db.o.aggregate([{$facet: {a: [{$futureStage: 1}]}}])",
                "$futureStage",
            ),
            (
                "db.o.aggregate([{$unionWith: {coll: 'p', pipeline: [{$newStage: 1}]}}])",
                "$newStage",
            ),
            ("db.o.find({$where: 'sleep(1000)'})", "$where"),
            ("db.o.find({$or: [{a: 1}, {$where: '1'}]})", "$where"),
            (
                "db.o.find({$expr: {$function: {body: 'x', args: [], lang: 'js'}}})",
                "$function",
            ),
            ("db.o.find({a: 1}, {b: {$function: {}}})", "$function"),
            (
                "db.o.aggregate([{$group: {_id: 1, x: {$accumulator: {}}}}])",
                "$accumulator",
            ),
            ("db.o.insertOne({a: 1})", "insert"),
            ("db.o.deleteMany({})", "delete"),
            ("db.runCommand({futureCommand: 1})", "futureCommand"),
            ("db.runCommand({Find: 'o'})", "Find"),
            ("db.runCommand({shutdown: 1})", "shutdown"),
            ("db.runCommand({mapReduce: 'o'})", "mapReduce"),
            (
                "db.runCommand({aggregate: 'o', pipeline: [{$out: 'x'}], cursor: {}})",
                "$out",
            ),
            ("db.runCommand({aggregate: 'o', cursor: {}})", "aggregate"),
            (
                "db.runCommand({explain: {delete: 'o', deletes: []}})",
                "delete",
            ),
            // Measuring runs the statement.
            (
                "db.o.aggregate([{$match: {}}, {$out: 'x'}]).explain('executionStats')",
                "$out",
            ),
            (
                "db.o.aggregate([{$merge: {into: 'x'}}]).explain('executionStats')",
                "$merge",
            ),
            ("db.o.createIndex({a: 1})", "createIndexes"),
            ("db.dropDatabase()", "dropDatabase"),
        ] {
            assert_eq!(judged(text), CommandEffect::Write(name.into()), "{text}");
        }
    }

    #[test]
    fn a_change_of_everything_is_told_from_one_of_some() {
        let of = |text: &str| match parse(text, Some("shop")) {
            Ok(Statement::Run(command)) => extent(&command.body),
            other => panic!("{text}: {other:?}"),
        };
        assert_eq!(of("db.o.find()"), []);
        assert_eq!(
            of("db.o.deleteMany({})"),
            [Extent::Delete { filtered: false }]
        );
        assert_eq!(
            of("db.o.deleteMany({a: 1})"),
            [Extent::Delete { filtered: true }]
        );
        assert_eq!(
            of("db.o.deleteOne({})"),
            [Extent::Delete { filtered: true }]
        );
        assert_eq!(
            of("db.o.updateMany({}, {$set: {a: 1}})"),
            [Extent::Update { filtered: false }]
        );
        assert_eq!(of("db.o.drop()"), [Extent::Delete { filtered: false }]);
        assert_eq!(of("db.o.insertOne({})"), [Extent::Insert]);
        assert_eq!(of("db.o.aggregate([{$out: 'x'}])"), [Extent::Unknown]);
    }
}
