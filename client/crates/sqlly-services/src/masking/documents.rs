//! Statements of document stores whose result cannot be masked by the names of
//! its columns, because a value can come back under a name that is not its
//! field's. The whole result is hidden then.

use std::ops::Range;

use serde_json::{Map, Value};
use sqlly_core::{DatabaseType, MaskRule, MaskingOverrides, RuleScope};
use sqlly_lang::docstore::mongo::{self, Command, Shape, Statement};
use sqlly_lang::docstore::{CatalogRequest, statement_spans};

use super::{
    MaskingRules, could_apply, glob_match, hides_every_column, identifiers, regex_inner, same_name,
    should_mask_field,
};

/// Whether nothing of the result of `sql`, run on `engine`, may be shown.
/// Always `false` for an engine that speaks SQL. When the engine is not known,
/// only a statement that no SQL engine would run counts. `None` for `sql` when
/// it is not known what a document store was asked.
pub fn hides_whole_result(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    sql: Option<&str>,
) -> bool {
    let names = FieldNames::new(rules, overrides, None);
    let known = match (engine, sql) {
        (Some(engine), _) if !engine.is_document_store() => None,
        (Some(_), None) => return names.any_rule(),
        (Some(engine), Some(sql)) => Some((engine, sql)),
        (None, Some(sql)) => store_of(sql).map(|engine| (engine, sql)),
        (None, None) => None,
    };
    known.is_some_and(|(engine, sql)| names.may_be_lost(engine, sql))
}

/// [`hides_whole_result`] for a saved result, of which only the text with its
/// parameters is known: what stood in their place could have been any name.
pub fn hides_saved_result(
    engine: Option<DatabaseType>,
    rules: &MaskingRules,
    overrides: &MaskingOverrides,
    source: Option<&str>,
) -> bool {
    match source.filter(|source| has_parameters(source)) {
        Some(source) => {
            let engine = engine.or_else(|| store_of(source));
            hides_whole_result(engine, rules, overrides, None)
        }
        None => hides_whole_result(engine, rules, overrides, source),
    }
}

/// Whether `source` has a place for a parameter in it: `:name`, `@name` or
/// `{{name}}`, outside of quotes and comments.
pub fn has_parameters(source: &str) -> bool {
    // With a backslash it is not clear where a string ends: look in all of it.
    let code = if source.contains('\\') {
        source.to_string()
    } else {
        let Some(code) = plain_code(source, CQL) else {
            return true;
        };
        code
    };
    let named = |(at, sign): (usize, &str)| {
        let before = code[..at].chars().next_back();
        let (name, _) = first_word(&code[at + 1..]);
        let joined =
            before.is_some_and(|c| is_word(c) || sign.starts_with(c) || (c == ']' && sign == ":"));
        // `{"open":true}` has no parameter.
        !joined
            && name.starts_with(|c: char| c.is_alphabetic() || c == '_')
            && code[at + 1..].starts_with(name)
            && !["true", "false", "null"].contains(&name)
    };
    code.contains("{{") || code.match_indices([':', '@']).any(named)
}

/// Whether the name after FROM in `sql` may not be the table that is read: it
/// stands for the container in Cosmos DB, and can be an index in DynamoDB.
pub fn table_is_unsure(engine: Option<DatabaseType>, sql: Option<&str>) -> bool {
    match engine {
        Some(DatabaseType::CosmosDb) => true,
        Some(DatabaseType::DynamoDb) => sql.is_none_or(|sql| {
            tables_after(sql, PARTIQL)
                .is_none_or(|tables| tables.iter().any(|(name, _)| name.contains('.')))
        }),
        Some(_) => false,
        None => sql.is_some_and(may_name_container),
    }
}

/// The store whose language `sql` is written in, if that is plain to see.
fn store_of(sql: &str) -> Option<DatabaseType> {
    let text = match CatalogRequest::parse(sql) {
        Some(CatalogRequest::Continue { statement, .. }) => statement,
        Some(_) => return None,
        None => sql.to_string(),
    };
    if may_name_container(&text) {
        return Some(DatabaseType::CosmosDb);
    }
    // The start of a statement tells its language, also when a string further
    // on does not end in one of them.
    [MONGO, CQL, COSMOS, PARTIQL]
        .into_iter()
        .find_map(|reading| store_of_code(&code_of(&scan(&text, reading).0)))
}

fn store_of_code(code: &str) -> Option<DatabaseType> {
    let code = code.trim_start();
    if code.starts_with("db.") || code.starts_with("db[") {
        return Some(DatabaseType::MongoDb);
    }
    let (select, list) = first_word(code);
    if !select.eq_ignore_ascii_case("select") {
        return None;
    }
    // JSON comes before DISTINCT, VALUE after it.
    let is_json = first_word(list).0.eq_ignore_ascii_case("json");
    let (word, rest) = first_word(without_limits(list));
    // `SELECT json FROM t` and `SELECT value, name FROM t` read a column.
    let (next, after_next) = first_word(rest);
    let sign = rest.trim_start().chars().next();
    let goes_on = !next.is_empty() && !AFTER_A_COLUMN.iter().any(|w| w.eq_ignore_ascii_case(next));
    if word.eq_ignore_ascii_case("value") {
        let starts_a_value = matches!(sign, Some(QUOTED | '{' | '[' | '(' | '@'));
        let renamed = is_new_name_of_a_column(next, after_next);
        (goes_on && !renamed || starts_a_value).then_some(DatabaseType::CosmosDb)
    } else if is_json {
        (goes_on || matches!(sign, Some(QUOTED | '*'))).then_some(DatabaseType::Cassandra)
    } else {
        None
    }
}

/// The list of a SELECT without `DISTINCT`, `TOP 5` and `TOP (5)` before it.
fn without_limits(list: &str) -> &str {
    let (word, rest) = first_word(list);
    if word.eq_ignore_ascii_case("distinct") {
        return without_limits(rest);
    }
    if !word.eq_ignore_ascii_case("top") {
        return list;
    }
    let count = rest.trim_start();
    if let Some((_, rest)) = count
        .strip_prefix('(')
        .and_then(|count| count.split_once(')'))
    {
        return without_limits(rest);
    }
    // `SELECT top FROM t` reads a column.
    let (number, rest) = first_word(count.strip_prefix('@').unwrap_or(count));
    let is_count = count.starts_with(|c: char| c == '@' || c.is_ascii_digit());
    if is_count && !number.is_empty() {
        without_limits(rest)
    } else {
        list
    }
}

/// Whether `next` in `SELECT value next…` renames a column called `value`:
/// `SELECT value v FROM settings`. In Cosmos DB, VALUE takes one expression,
/// and a name that stands alone there is one that FROM or JOIN introduces.
fn is_new_name_of_a_column(next: &str, after: &str) -> bool {
    if next.is_empty() {
        return false;
    }
    let after = after.trim_start();
    if after.starts_with(',') {
        return true;
    }
    let (from, sources) = first_word(after);
    from.eq_ignore_ascii_case("from") && !words(sources).any(|w| w.eq_ignore_ascii_case(next))
}

/// Words that can follow a column in a list of SELECT.
const AFTER_A_COLUMN: &[&str] = &[
    "AND",
    "AS",
    "BETWEEN",
    "COLLATE",
    "EXCEPT",
    "FROM",
    "GROUP",
    "IN",
    "INTERSECT",
    "INTO",
    "IS",
    "LIKE",
    "LIMIT",
    "OR",
    "ORDER",
    "UNION",
    "WHERE",
];

/// The masking rules as they apply to the field names in a statement.
pub struct FieldNames<'a> {
    rules: &'a MaskingRules,
    overrides: &'a MaskingOverrides,
    /// The collection the statement reads, when known.
    collection: Option<&'a str>,
    /// The names in the statement that stand for a table, without those of
    /// `collection`. `None` when they are not known.
    tables: Option<Vec<String>>,
}

impl<'a> FieldNames<'a> {
    pub fn new(
        rules: &'a MaskingRules,
        overrides: &'a MaskingOverrides,
        collection: Option<&'a str>,
    ) -> Self {
        Self {
            rules,
            overrides,
            collection,
            tables: None,
        }
    }

    /// The same rules for a statement that reads `tables`, as [`Self::others`]
    /// gives them.
    fn over(&self, tables: &[String]) -> Self {
        let known = self.collection.is_some() || !tables.is_empty();
        let names = tables.iter().flat_map(|table| parts_of(table));
        Self {
            rules: self.rules,
            overrides: self.overrides,
            collection: self.collection,
            tables: known.then(|| names.map(str::to_string).collect()),
        }
    }

    /// `tables` without the collection that is known already.
    fn others(&self, mut tables: Vec<String>) -> Vec<String> {
        if let Some(own) = self.collection {
            tables.retain(|table| {
                !parts_of(table).any(|part| same_name(part, own))
                    && !parts_of(own).any(|part| same_name(part, table))
            });
        }
        tables
    }

    /// Whether a rule hides every column of `table`, which whoever masks the
    /// columns by name does not know of: `seen` are the names they go by.
    fn covers_unseen(&self, table: &str, seen: &[String]) -> bool {
        let covered: Vec<&str> = parts_of(table)
            .filter(|part| {
                let part = [part.to_string()];
                self.all_rules()
                    .any(|rule| hides_every_column(rule) && could_apply(rule, "field", Some(&part)))
            })
            .collect();
        let is_seen = |part: &&str| seen.iter().any(|name| same_name(name, part));
        !covered.is_empty() && !covered.iter().any(is_seen)
    }

    fn all_rules(&self) -> impl Iterator<Item = &'a MaskRule> + use<'a> {
        self.overrides.include.iter().chain(&self.rules.patterns)
    }

    fn any_rule(&self) -> bool {
        self.rules.enabled && !(self.rules.patterns.is_empty() && self.overrides.include.is_empty())
    }

    /// Whether `sql`, a script for the store `db`, can return a hidden value
    /// under another name than its field's: it names a hidden field where the
    /// language can rename it, or what it returns cannot be told from its text.
    pub fn may_be_lost(&self, db: DatabaseType, sql: &str) -> bool {
        if !self.any_rule() {
            return false;
        }
        let statement = match CatalogRequest::parse(sql) {
            Some(CatalogRequest::Continue { statement, .. }) => statement,
            Some(_) => return false,
            None => sql.to_string(),
        };
        let seen = match self.collection {
            Some(_) => Vec::new(),
            None => identifiers(sql),
        };
        statement_spans(db, &statement)
            .into_iter()
            .any(|(start, end)| {
                let statement = &statement[start..end];
                let tables = self.others(tables_of(db, statement));
                tables.iter().any(|table| self.covers_unseen(table, &seen))
                    || self.over(&tables).lost_in(db, statement)
            })
    }

    fn lost_in(&self, db: DatabaseType, statement: &str) -> bool {
        match db {
            DatabaseType::MongoDb => match mongo::parse(statement, None) {
                Ok(Statement::Use(_)) => false,
                Ok(Statement::Run(command)) => self.lost_in_mongo(&command),
                Err(_) => true,
            },
            DatabaseType::CosmosDb => self.lost_in_cosmos(statement),
            DatabaseType::Cassandra => self.lost_in_cql(statement),
            DatabaseType::DynamoDb => self.lost_in_dynamo(statement),
            DatabaseType::Firestore => self.lost_in_firestore(statement),
            DatabaseType::Qdrant => match operation(statement) {
                // A score or an order can be the value of a field.
                Some(("query", Some(body))) => self.text_in(&Value::Object(body)),
                Some((
                    "collection" | "count" | "points" | "scroll" | "upsert" | "delete"
                    | "setPayload",
                    Some(_),
                )) => false,
                _ => true,
            },
            DatabaseType::Pinecone => !matches!(
                operation(statement),
                Some((
                    "fetch"
                        | "list"
                        | "query"
                        | "records"
                        | "stats"
                        | "upsert"
                        | "update"
                        | "delete",
                    Some(_)
                ))
            ),
            _ => true,
        }
    }

    fn lost_in_mongo(&self, command: &Command) -> bool {
        let body = &command.body;
        let name = body.keys().next().map(String::as_str).unwrap_or_default();
        match (name, command.shape) {
            ("find", Shape::Cursor) => {
                // The keys of the index come back without their fields.
                body.get("returnKey")
                    .is_some_and(|asked| *asked != Value::Bool(false))
                    || body
                        .get("projection")
                        .is_some_and(|projection| self.lost_in_projection(projection))
            }
            (_, Shape::Count) => false,
            // A pipeline can also be asked to explain itself.
            ("aggregate", Shape::Cursor) => {
                body.contains_key("explain")
                    || body
                        .get("pipeline")
                        .is_none_or(|pipeline| self.reaches_hidden(pipeline))
            }
            ("distinct", shape) => shape != Shape::Distinct,
            ("findAndModify", Shape::Field(_)) => {
                let fields = body.get("fields");
                let update = body.get("update");
                fields.is_some_and(|fields| self.lost_in_projection(fields))
                    || update.is_some_and(|update| match update {
                        Value::Array(_) => self.reaches_hidden(update),
                        // The new name says nothing about the old one.
                        other => other.get("$rename").is_some(),
                    })
            }
            // What these answer with holds no document.
            (
                "buildInfo" | "collMod" | "collStats" | "connectionStatus" | "count" | "create"
                | "createIndexes" | "dataSize" | "dbStats" | "delete" | "drop" | "dropDatabase"
                | "dropIndexes" | "hello" | "hostInfo" | "insert" | "listCollections"
                | "listDatabases" | "listIndexes" | "ping" | "renameCollection" | "rolesInfo"
                | "serverStatus" | "update" | "usersInfo",
                _,
            ) => false,
            // `explain` and `currentOp` quote filters, `mapReduce` runs a
            // script, and a newer server has commands nobody looked at yet.
            _ => true,
        }
    }

    /// Whether a projection gives a field another name. Listing a field, or
    /// leaving it out, does not.
    fn lost_in_projection(&self, projection: &Value) -> bool {
        let Value::Object(fields) = projection else {
            return !projection.is_null();
        };
        fields.values().any(|value| match value {
            Value::Bool(_) | Value::Number(_) => false,
            Value::Object(inner) if !inner.keys().any(|key| key.starts_with('$')) => {
                self.lost_in_projection(value)
            }
            other => self.reaches_hidden(other),
        })
    }

    /// Whether a part of a MongoDB command names a hidden field anywhere. Its
    /// value can then come out under any other name. The same goes for a
    /// pipeline that can reach a field without its name.
    pub fn named_in(&self, value: &Value) -> bool {
        if !self.any_rule() {
            return false;
        }
        if self.collection.is_none() {
            return self.reaches_hidden(value);
        }
        let mut tables = Vec::new();
        collections_in(value, &mut tables);
        let tables = self.others(tables);
        tables.iter().any(|table| self.covers_unseen(table, &[]))
            || self.over(&tables).reaches_hidden(value)
    }

    fn reaches_hidden(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.hides_part_of(text.trim_start_matches('$')),
            Value::Array(items) => items.iter().any(|item| self.reaches_hidden(item)),
            Value::Object(map) => map
                .iter()
                .any(|(key, value)| self.reaches_hidden_by(key, value)),
            _ => false,
        }
    }

    fn reaches_hidden_by(&self, key: &str, value: &Value) -> bool {
        let by_name = match key {
            // A field's name becomes a value, a document one text, or a script
            // or the server's own log is asked.
            "$objectToArray"
            | "$toString"
            | "$convert"
            | "$serializeEJSON"
            | "$function"
            | "$accumulator"
            | "$where"
            | "$currentOp"
            | "$planCacheStats"
            | "$listSampledQueries"
            | "$querySettings" => true,
            "$getField" => has_computed_name(value),
            // Others quote the text that was found or the key of an index.
            "$meta" => !matches!(
                value.as_str(),
                Some("score" | "searchScore" | "textScore" | "vectorSearchScore")
            ),
            key => !key.starts_with('$') && self.hides_part_of(key),
        };
        by_name
            || match (key, value) {
                // The name of a collection is not a field.
                ("$unionWith", Value::String(_)) => false,
                ("$lookup" | "$graphLookup" | "$unionWith", Value::Object(stage)) => stage
                    .iter()
                    .filter(|(key, _)| !matches!(key.as_str(), "from" | "coll"))
                    .any(|(key, value)| self.reaches_hidden_by(key, value)),
                _ => self.reaches_hidden(value),
            }
    }

    /// Whether a dotted path is, or leads through, a hidden field.
    fn hides_part_of(&self, path: &str) -> bool {
        path.match_indices('.')
            .map(|(at, _)| &path[..at])
            .chain([path])
            .any(|part| !part.is_empty() && self.hides(part))
            || path.split('.').any(|name| self.in_longer_rule(name))
    }

    fn hides(&self, name: &str) -> bool {
        let hides = |table: Option<&str>, words: Option<&[String]>| {
            should_mask_field(self.rules, self.overrides, name, table, words)
        };
        let tables = self.tables.as_deref();
        if self.collection.is_none() {
            return hides(None, tables);
        }
        hides(self.collection, None)
            || tables.is_some_and(|tables| !tables.is_empty() && hides(None, Some(tables)))
    }

    /// Whether `name` is part of a rule for a longer path, such as
    /// `profile.ssn`: what is read from the middle of the path has lost the
    /// names before it. A regular expression with a dot could be any path.
    fn in_longer_rule(&self, name: &str) -> bool {
        let part_of = |rule: &MaskRule| {
            if let Some(inner) = regex_inner(&rule.pattern) {
                return rule.scope == RuleScope::ColumnName
                    && (inner.contains("\\.") || inner.contains("[.]"));
            }
            let parts: Vec<&str> = rule.pattern.split('.').collect();
            // The first part of a rule for a table is the table.
            let parts = match rule.scope {
                RuleScope::ColumnName => &parts[..],
                RuleScope::TableDotColumn => &parts[1..],
            };
            // `profile.*` is met by `profile`: its star says nothing.
            let says_nothing = |part: &str| part.chars().all(|c| matches!(c, '*' | '?'));
            parts.len() > 1
                && parts
                    .iter()
                    .map(|part| part.trim_end_matches("[]"))
                    .any(|part| !says_nothing(part) && glob_match(part, name))
        };
        !name.is_empty() && self.all_rules().any(part_of)
    }

    /// Whether `text` has a hidden field's name in it, as a word, in quotes or
    /// as one part of a path.
    fn text_names(&self, text: &str) -> bool {
        let named = |name: &str| self.hides(name) || self.in_longer_rule(name);
        let quoted = ['\'', '"', '`']
            .into_iter()
            .flat_map(|quote| text.split(quote));
        words(text).any(named)
            || quoted
                .flat_map(|part| part.split('.'))
                .map(str::trim)
                .any(|name| !name.is_empty() && named(name))
    }

    /// [`Self::text_names`] of every text in a request. The names of the
    /// request's own settings do not count, nor do those of tables.
    fn text_in(&self, request: &Value) -> bool {
        match request {
            Value::Object(map) => map.iter().any(|(key, value)| self.setting_in(key, value)),
            other => self.nested_text_in(other),
        }
    }

    fn setting_in(&self, key: &str, value: &Value) -> bool {
        match (key, value) {
            ("Statement", Value::String(text)) => self.partiql_names(text),
            (
                "TableName" | "IndexName" | "collection" | "collectionId" | "document" | "parent"
                | "database",
                Value::String(_),
            ) => false,
            ("RequestItems", Value::Object(tables)) => {
                tables.values().any(|value| self.nested_text_in(value))
            }
            _ => self.nested_text_in(value),
        }
    }

    fn partiql_names(&self, statement: &str) -> bool {
        tables_after(statement, PARTIQL).is_none_or(|tables| {
            let tables = tables.into_iter().map(|(_, at)| at).collect();
            self.text_names(&without(statement, tables))
        })
    }

    fn nested_text_in(&self, value: &Value) -> bool {
        match value {
            Value::String(text) => self.text_names(text),
            Value::Array(items) => items.iter().any(|item| self.nested_text_in(item)),
            Value::Object(map) => map
                .iter()
                .any(|(key, value)| self.text_names(key) || self.setting_in(key, value)),
            _ => false,
        }
    }

    fn lost_in_cosmos(&self, statement: &str) -> bool {
        match operation(statement) {
            None => self.lost_in_cosmos_query(without_leading_comments(statement)),
            // These answer with the document as it is stored.
            Some((
                "ReadDocument" | "CreateDocument" | "UpsertDocument" | "ReplaceDocument"
                | "DeleteDocument",
                Some(_),
            )) => false,
            Some(("Query", Some(body))) => {
                let query = body.get("query").and_then(Value::as_str);
                query.is_none_or(|query| self.lost_in_cosmos_query(query))
                    || body
                        .get("parameters")
                        .is_some_and(|given| self.nested_text_in(given))
            }
            Some(_) => true,
        }
    }

    fn lost_in_cosmos_query(&self, query: &str) -> bool {
        let (Some(code), Some(pieces)) = (plain_code(query, COSMOS), pieces(query, COSMOS)) else {
            return true;
        };
        // The name after FROM stands for the container, `c.a` for a field.
        let alias = |(name, at): &(String, Range<usize>)| {
            !name.contains('.') && !query[at.end..].trim_start().starts_with('[')
        };
        let not_fields = tables_among(&pieces)
            .into_iter()
            .filter(alias)
            .chain(container_lines(query, COSMOS))
            .map(|(_, at)| at)
            .collect();
        pieces.iter().any(|piece| self.names_by_escape(piece))
            || self.text_names(&without(query, not_fields))
            || calls_unknown(&code, COSMOS_CALLS)
            || has_computed_index(&code)
    }

    /// Whether an escape in `piece` writes a hidden name in another way.
    fn names_by_escape(&self, piece: &Piece<'_>) -> bool {
        if !piece.text.contains('\\') {
            return false;
        }
        if !matches!(piece.kind, Kind::Name | Kind::Text) {
            return true;
        }
        let mut name = String::new();
        let mut inside = piece.text[1..piece.text.len() - 1].chars();
        while let Some(c) = inside.next() {
            match (c, inside.clone().next()) {
                ('\\', Some(sign @ ('\'' | '"' | '\\' | '/'))) => {
                    name.push(sign);
                    inside.next();
                }
                // `\u0073` is a letter.
                ('\\', _) => return true,
                _ => name.push(c),
            }
        }
        !name.is_empty() && self.hides_part_of(&name)
    }

    fn lost_in_cql(&self, statement: &str) -> bool {
        // `$$` starts a string that quotes cannot be told apart in.
        if statement.contains("$$") {
            return true;
        }
        let (Some(code), Some(pieces)) = (plain_code(statement, CQL), pieces(statement, CQL))
        else {
            return true;
        };
        let mut words = words(&code);
        // Only a SELECT returns values under names it can choose.
        if !words
            .next()
            .is_some_and(|word| word.eq_ignore_ascii_case("select"))
        {
            return false;
        }
        // The function `token(…)` is not a field.
        let token = pieces.windows(2).filter(|two| {
            two[0].kind == Kind::Word
                && two[0].text.eq_ignore_ascii_case("token")
                && two[1].text == "("
        });
        let not_fields = tables_among(&pieces)
            .into_iter()
            .map(|(_, at)| at)
            .chain(token.map(|two| two[0].range()))
            .collect();
        // `SELECT JSON` puts the whole row into one text.
        words.any(|word| word.eq_ignore_ascii_case("json"))
            || self.text_names(&without(statement, not_fields))
            || calls_unknown(&code, CQL_CALLS)
    }

    fn lost_in_dynamo(&self, statement: &str) -> bool {
        let Some((name, body)) = operation(statement) else {
            return self.partiql_names(statement);
        };
        let Some(body) = body else {
            return true;
        };
        let request = Value::Object(body);
        match name {
            // Without a list of fields these return whole items.
            "Scan" | "Query" | "GetItem" | "BatchGetItem" | "TransactGetItems" => {
                (has_key(&request, "ProjectionExpression") || has_key(&request, "AttributesToGet"))
                    && self.text_in(&request)
            }
            "DescribeTable" | "DescribeTimeToLive" | "ListTables" | "PutItem" | "DeleteItem"
            | "BatchWriteItem" | "TransactWriteItems" => false,
            // An update can copy one attribute into another and return it.
            "ExecuteStatement" | "UpdateItem" => self.text_in(&request),
            _ => true,
        }
    }

    fn lost_in_firestore(&self, statement: &str) -> bool {
        let Some((name, body)) = operation(statement) else {
            // A query on its own.
            return match object_in(without_leading_comments(statement)) {
                Some(query) => {
                    let query = Value::Object(query);
                    has_key(&query, "findNearest") && self.text_in(&query)
                }
                None => true,
            };
        };
        let Some(body) = body else {
            return true;
        };
        let request = Value::Object(body);
        match name {
            "get" => false,
            // A distance is returned under a name of the statement's choice.
            "runQuery" => has_key(&request, "findNearest") && self.text_in(&request),
            // So is a total, and a changed value comes back without a name.
            "runAggregationQuery" => self.text_in(&request),
            "commit" => {
                (has_key(&request, "transform") || has_key(&request, "updateTransforms"))
                    && self.text_in(&request)
            }
            _ => true,
        }
    }
}

/// Whether `$getField` works out which field it reads.
fn has_computed_name(spec: &Value) -> bool {
    let field = spec.get("field").unwrap_or(spec);
    let literal = field.get("$literal").is_some_and(Value::is_string);
    let plain = field.as_str().is_some_and(|name| !name.starts_with('$'));
    !(literal || plain)
}

fn has_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => {
            map.contains_key(key) || map.values().any(|inner| has_key(inner, key))
        }
        Value::Array(items) => items.iter().any(|item| has_key(item, key)),
        _ => false,
    }
}

/// Functions of Cosmos DB, and words before a bracket, that make nothing of a
/// whole document: a number, a yes or no, or a part of the text they are given.
const COSMOS_CALLS: &[&str] = &[
    "ABS",
    "AND",
    "ARRAY",
    "ARRAY_CONTAINS",
    "ARRAY_LENGTH",
    "ARRAY_SLICE",
    "AVG",
    "BETWEEN",
    "BY",
    "CEILING",
    "CONCAT",
    "CONTAINS",
    "COUNT",
    "COUNTIF",
    "DATETIMEADD",
    "DATETIMEDIFF",
    "DATETIMEPART",
    "DATETIMETOTIMESTAMP",
    "ENDSWITH",
    "EXISTS",
    "FLOOR",
    "FROM",
    "GETCURRENTDATETIME",
    "GETCURRENTTIMESTAMP",
    "IN",
    "INDEX_OF",
    "IS_ARRAY",
    "IS_BOOL",
    "IS_DEFINED",
    "IS_NULL",
    "IS_NUMBER",
    "IS_OBJECT",
    "IS_PRIMITIVE",
    "IS_STRING",
    "JOIN",
    "LEFT",
    "LENGTH",
    "LIKE",
    "LOWER",
    "LTRIM",
    "MAX",
    "MIN",
    "NOT",
    "OR",
    "REGEXMATCH",
    "REPLACE",
    "REVERSE",
    "RIGHT",
    "ROUND",
    "RTRIM",
    "SELECT",
    "STARTSWITH",
    "STRINGEQUALS",
    "ST_DISTANCE",
    "SUBSTRING",
    "SUM",
    "TOP",
    "TRIM",
    "UPPER",
    "VALUE",
    "VECTORDISTANCE",
    "WHERE",
];

/// The same for Cassandra and ScyllaDB.
const CQL_CALLS: &[&str] = &[
    "AND",
    "AVG",
    "CAST",
    "COUNT",
    "DATEOF",
    "IN",
    "MAX",
    "MAXTIMEUUID",
    "MIN",
    "MINTIMEUUID",
    "NOW",
    "SUM",
    "TODATE",
    "TOKEN",
    "TOTIMESTAMP",
    "TOUNIXTIMESTAMP",
    "TO_DATE",
    "TO_TIMESTAMP",
    "TO_UNIX_TIMESTAMP",
    "TTL",
    "UNIXTIMESTAMPOF",
    "UUID",
    "WHERE",
    "WRITETIME",
];

/// Stands for a quoted string or name in [`plain_code`].
const QUOTED: char = '\u{0}';

/// How a language writes comments and strings.
#[derive(Clone, Copy)]
struct Reading {
    /// `//` starts a comment.
    slashes: bool,
    /// A backslash keeps the next quote from ending a string. Where it does
    /// not, a doubled quote reads as two strings side by side.
    escapes: bool,
}

const COSMOS: Reading = Reading {
    slashes: false,
    escapes: true,
};
const CQL: Reading = Reading {
    slashes: true,
    escapes: false,
};
const PARTIQL: Reading = Reading {
    slashes: false,
    escapes: false,
};
const MONGO: Reading = Reading {
    slashes: true,
    escapes: true,
};

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Word,
    /// In double quotes.
    Name,
    /// In single quotes.
    Text,
    Comment,
    Blank,
    /// One other sign.
    Sign,
}

/// A part of a statement, as it stands there.
struct Piece<'a> {
    start: usize,
    text: &'a str,
    kind: Kind,
}

impl Piece<'_> {
    fn range(&self) -> Range<usize> {
        self.start..self.start + self.text.len()
    }
}

/// All parts of `text`, and whether every string and comment in it ends. The
/// first that does not is the last part.
fn scan(text: &str, reading: Reading) -> (Vec<Piece<'_>>, bool) {
    let mut parts = Vec::new();
    let mut start = 0;
    while let Some(first) = text[start..].chars().next() {
        let rest = &text[start..];
        let (kind, length) = match first {
            '"' => (Kind::Name, string_length(rest, reading)),
            '\'' => (Kind::Text, string_length(rest, reading)),
            _ if rest.starts_with("--") || (reading.slashes && rest.starts_with("//")) => (
                Kind::Comment,
                Some(rest.find(['\n', '\r']).unwrap_or(rest.len())),
            ),
            _ if rest.starts_with("/*") => (Kind::Comment, rest[2..].find("*/").map(|end| end + 4)),
            c if is_word(c) => (
                Kind::Word,
                Some(rest.find(|c: char| !is_word(c)).unwrap_or(rest.len())),
            ),
            c if c.is_whitespace() => (Kind::Blank, Some(c.len_utf8())),
            c => (Kind::Sign, Some(c.len_utf8())),
        };
        parts.push(Piece {
            start,
            text: &rest[..length.unwrap_or(rest.len())],
            kind,
        });
        let Some(length) = length else {
            return (parts, false);
        };
        start += length;
    }
    (parts, true)
}

/// The length of the string that `text` starts with, with its quotes.
fn string_length(text: &str, reading: Reading) -> Option<usize> {
    let quote = text.chars().next()?;
    let mut escaped = false;
    for (at, c) in text.char_indices().skip(1) {
        if escaped {
            escaped = false;
        } else if reading.escapes && c == '\\' {
            escaped = true;
        } else if c == quote {
            return Some(at + c.len_utf8());
        }
    }
    None
}

/// `parts` with a mark for whatever is in quotes and without comments.
fn code_of(parts: &[Piece<'_>]) -> String {
    let mut code = String::new();
    for part in parts {
        match part.kind {
            Kind::Name | Kind::Text => code.push(QUOTED),
            Kind::Comment => code.push(' '),
            Kind::Word | Kind::Blank | Kind::Sign => code.push_str(part.text),
        }
    }
    code
}

/// [`code_of`] all of `text`, `None` when a string or a comment does not end.
fn plain_code(text: &str, reading: Reading) -> Option<String> {
    let (parts, ends) = scan(text, reading);
    ends.then(|| code_of(&parts))
}

/// The parts of `text` without blanks and comments. `None` as for
/// [`plain_code`].
fn pieces(text: &str, reading: Reading) -> Option<Vec<Piece<'_>>> {
    let (mut parts, ends) = scan(text, reading);
    parts.retain(|part| !matches!(part.kind, Kind::Blank | Kind::Comment));
    ends.then_some(parts)
}

/// The tables that `statement` names after FROM, INTO and UPDATE, and where.
fn tables_after(statement: &str, reading: Reading) -> Option<Vec<(String, Range<usize>)>> {
    pieces(statement, reading).map(|pieces| tables_among(&pieces))
}

fn tables_among(pieces: &[Piece<'_>]) -> Vec<(String, Range<usize>)> {
    let mut tables = Vec::new();
    for (at, piece) in pieces.iter().enumerate() {
        let after_a_dot = at > 0 && pieces[at - 1].text == ".";
        let leads = ["FROM", "INTO", "UPDATE"]
            .iter()
            .any(|word| word.eq_ignore_ascii_case(piece.text));
        if piece.kind != Kind::Word || after_a_dot || !leads {
            continue;
        }
        let rest = &pieces[at + 1..];
        let mut name = String::new();
        let mut end = 0;
        // `a`, `a.b`, `"a"."b"`.
        for (nth, part) in rest.iter().enumerate() {
            if nth % 2 == 1 {
                if part.text == "." {
                    continue;
                }
                break;
            }
            if !matches!(part.kind, Kind::Word | Kind::Name) {
                break;
            }
            if nth > 0 {
                name.push('.');
            }
            name.push_str(part.text.trim_matches('"'));
            end = part.range().end;
        }
        if let Some(first) = rest.first().filter(|_| !name.is_empty()) {
            tables.push((name, first.start..end));
        }
    }
    tables
}

/// `text` with a blank in place of each of `ranges`.
fn without(text: &str, mut ranges: Vec<Range<usize>>) -> String {
    ranges.sort_unstable_by_key(|range| range.start);
    let mut left = String::with_capacity(text.len());
    let mut from = 0;
    for range in ranges {
        if range.start >= from {
            left.push_str(&text[from..range.start]);
            left.push(' ');
            from = range.end;
        }
    }
    left.push_str(&text[from..]);
    left
}

/// The containers named in comments such as `-- container: orders`, and where.
fn container_lines(text: &str, reading: Reading) -> Vec<(String, Range<usize>)> {
    let (parts, _) = scan(text, reading);
    parts
        .iter()
        .filter(|part| part.kind == Kind::Comment)
        .filter_map(|part| Some((container_named(part.text)?, part.range())))
        .collect()
}

fn container_named(comment: &str) -> Option<String> {
    let (key, name) = comment.strip_prefix("--")?.split_once(':')?;
    key.trim()
        .eq_ignore_ascii_case("container")
        .then(|| name.trim().to_string())
}

/// Whether `text`, whose language is not known, names a container. When none
/// of the languages makes sense of its quotes, every line counts.
fn may_name_container(text: &str) -> bool {
    let readings = [COSMOS, PARTIQL];
    let is_clear = readings.iter().any(|reading| scan(text, *reading).1);
    readings
        .iter()
        .any(|reading| !container_lines(text, *reading).is_empty())
        || !is_clear
            && text
                .lines()
                .any(|line| container_named(line.trim_start()).is_some())
}

/// The tables, collections or containers that `statement` names. Empty when
/// none is found.
fn tables_of(db: DatabaseType, statement: &str) -> Vec<String> {
    let mut tables = Vec::new();
    if db == DatabaseType::MongoDb {
        if let Ok(Statement::Run(command)) = mongo::parse(statement, None) {
            let own = command.body.values().next().and_then(Value::as_str);
            tables.extend(own.map(str::to_string));
            collections_in(&Value::Object(command.body), &mut tables);
        }
        return tables;
    }
    if db == DatabaseType::CosmosDb {
        let named = container_lines(statement, COSMOS);
        tables.extend(named.into_iter().map(|(name, _)| name));
    }
    let request = match operation(statement) {
        Some((_, request)) => request,
        None => object_in(without_leading_comments(statement)),
    };
    if let Some(request) = request {
        tables_in(&Value::Object(request), &mut tables);
    } else if matches!(db, DatabaseType::DynamoDb | DatabaseType::Cassandra) {
        let cassandra = db == DatabaseType::Cassandra;
        let named = tables_after(statement, if cassandra { CQL } else { PARTIQL });
        tables.extend(named.into_iter().flatten().map(|(name, _)| name));
    }
    tables.retain(|name| !name.is_empty());
    tables
}

/// Adds the tables that the JSON of a request names.
fn tables_in(request: &Value, tables: &mut Vec<String>) {
    match request {
        Value::Object(map) => {
            for (key, value) in map {
                match (key.as_str(), value) {
                    (
                        "TableName" | "container" | "collection" | "collectionId" | "document"
                        | "parent" | "path" | "name" | "index" | "namespace",
                        Value::String(name),
                    ) => tables.push(name.clone()),
                    ("Statement", Value::String(text)) => {
                        let named = tables_after(text, PARTIQL);
                        tables.extend(named.into_iter().flatten().map(|(name, _)| name));
                    }
                    ("RequestItems", Value::Object(items)) => {
                        tables.extend(items.keys().cloned());
                    }
                    _ => tables_in(value, tables),
                }
            }
        }
        Value::Array(items) => items.iter().for_each(|item| tables_in(item, tables)),
        _ => {}
    }
}

/// Adds the collections that a pipeline joins.
fn collections_in(pipeline: &Value, tables: &mut Vec<String>) {
    match pipeline {
        Value::Object(map) => {
            for (key, value) in map {
                let joined = match key.as_str() {
                    "$lookup" | "$graphLookup" => value.get("from"),
                    "$unionWith" => Some(value),
                    _ => None,
                };
                let name = joined
                    .and_then(|joined| joined.as_str().or_else(|| joined.get("coll")?.as_str()));
                tables.extend(name.map(str::to_string));
                collections_in(value, tables);
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collections_in(item, tables)),
        _ => {}
    }
}

/// `name`, and its parts when it is a path: `shop.orders`, `orders/1`.
fn parts_of(name: &str) -> impl Iterator<Item = &str> {
    let parts = name.split(['.', '/']);
    std::iter::once(name).chain(parts.filter(move |part| !part.is_empty() && *part != name))
}

/// The word that `text` starts with, after blanks, and what follows it.
fn first_word(text: &str) -> (&str, &str) {
    let text = text.trim_start();
    text.split_at(text.find(|c: char| !is_word(c)).unwrap_or(text.len()))
}

/// Whether `code` calls a function that is not one of `known`.
fn calls_unknown(code: &str, known: &[&str]) -> bool {
    code.match_indices('(').any(|(at, _)| {
        let before = code[..at].trim_end();
        // `"name"(…)`, and `c["name"](…)`.
        if before.ends_with([QUOTED, ']']) {
            return true;
        }
        let start = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_word(*c))
            .last()
            .map_or(before.len(), |(start, _)| start);
        let name = &before[start..];
        // `udf.count(` and `keyspace.count(` are functions of somebody's own.
        !name.is_empty()
            && (before[..start].trim_end().ends_with('.')
                || !known.iter().any(|known| known.eq_ignore_ascii_case(name)))
    })
}

/// Whether `code` reads a field by a name it works out: `c[…]` with anything
/// but a quoted name, a parameter or a position.
fn has_computed_index(code: &str) -> bool {
    code.match_indices('[').any(|(at, _)| {
        let indexes = code[..at]
            .trim_end()
            .ends_with(|c: char| is_word(c) || matches!(c, ']' | ')' | QUOTED));
        let inside = code[at + 1..].split(']').next().unwrap_or_default().trim();
        let position = !inside.is_empty() && inside.chars().all(|c| c.is_ascii_digit());
        let parameter = inside
            .strip_prefix('@')
            .is_some_and(|name| !name.is_empty() && name.chars().all(is_word));
        indexes && !(position || parameter || inside.chars().eq([QUOTED]))
    })
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !is_word(c))
        .filter(|word| !word.is_empty())
}

/// `text` from its first line that is neither blank nor a comment.
fn without_leading_comments(text: &str) -> &str {
    let mut text = text.trim_start();
    while text.starts_with("--") || text.starts_with("//") {
        text = text
            .split_once('\n')
            .map_or("", |(_, rest)| rest.trim_start());
    }
    text
}

fn object_in(text: &str) -> Option<Map<String, Value>> {
    let text = text.trim().trim_end_matches(';').trim_end();
    serde_json::from_str(text).ok()
}

/// A statement written as an operation and its JSON: the name, and the JSON
/// when it can be read. `None` for any other statement.
fn operation(statement: &str) -> Option<(&str, Option<Map<String, Value>>)> {
    let text = without_leading_comments(statement);
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    let (name, rest) = text.split_at(end);
    let rest = rest.trim_start();
    // `SELECT {"id": c.id} FROM c` is a query that builds an object.
    if name.is_empty() || name.eq_ignore_ascii_case("select") || !rest.starts_with('{') {
        return None;
    }
    Some((name, object_in(rest)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use DatabaseType::{
        Cassandra, CosmosDb, DynamoDb, Firestore, MongoDb, Pinecone, Postgres, Qdrant,
    };

    fn hides_all_with(rule: &str, db: DatabaseType, sql: &str) -> bool {
        let overrides = MaskingOverrides {
            include: vec![MaskRule {
                pattern: rule.to_string(),
                scope: RuleScope::ColumnName,
            }],
            exclude: Vec::new(),
        };
        let rules = MaskingRules {
            enabled: true,
            patterns: Vec::new(),
        };
        hides_whole_result(Some(db), &rules, &overrides, Some(sql))
    }

    fn check(db: DatabaseType, lost: &[&str], by_name: &[&str]) {
        for sql in lost {
            assert!(hides_all_with("ssn", db, sql), "shown: {sql}");
        }
        for sql in by_name {
            assert!(!hides_all_with("ssn", db, sql), "hidden: {sql}");
        }
    }

    #[test]
    fn mongodb() {
        check(
            MongoDb,
            &[
                "db.p.aggregate([{$group: {_id: '$ssn'}}])",
                "db.p.aggregate([{$project: {x: '$ssn.number'}}])",
                "db.p.aggregate([{$sortByCount: '$ssn'}])",
                "db.p.aggregate([{$project: {x: {$objectToArray: '$$ROOT'}}}])",
                "db.p.aggregate([{$project: {x: {$toString: '$$ROOT'}}}])",
                "db.p.aggregate([{$planCacheStats: {}}])",
                "db.p.find({}, {x: '$ssn'})",
                "db.p.find({}, {a: {x: '$ssn'}})",
                "db.p.find({}, {x: {$ifNull: ['$ssn', 1]}})",
                "db.p.find({ssn: '1'}).explain()",
                "db.p.findOneAndUpdate({a: 1}, [{$set: {x: '$ssn'}}])",
                "db.p.findOneAndUpdate({a: 1}, {$rename: {ssn: 'x'}}, {returnDocument: 'after'})",
                "db.p.findOneAndDelete({a: 1}, {projection: {x: '$ssn'}})",
                "db.runCommand({distinct: 'p', key: 'ssn'})",
                "db.p.find({}, {k: {$meta: 'sortKey'}})",
                "db.p.find({}, {k: {$meta: 'indexKey'}})",
                "db.p.aggregate([{$set: {k: {$meta: 'searchHighlights'}}}])",
                "db.runCommand({find: 'p', filter: {ssn: '1'}, returnKey: true})",
                "db.p.aggregate([{$lookup: {from: 'q', localField: 'ssn', foreignField: 'a', as: 'x'}}])",
                "db.runCommand({findAndModify: 'p', query: {}, remove: true})",
                "db.runCommand({mapReduce: 'p', map: 'm', reduce: 'r', out: {inline: 1}})",
                "db.runCommand({explain: {find: 'p', filter: {ssn: '1'}}})",
                "db.currentOp()",
                "db.p.find()\ndb.p.aggregate([{$group: {_id: '$ssn'}}])",
                "this is not a statement",
            ],
            &[
                "",
                "use shop",
                "db.p.find()",
                "db.p.find({ssn: '1'}).sort({ssn: 1})",
                "db.p.find({}, {ssn: 1, name: 1, _id: 0})",
                "db.p.find({}, {ssn: {number: 1}})",
                "db.p.distinct('ssn')",
                "db.p.distinct('city')",
                "db.p.countDocuments({ssn: '1'})",
                "db.p.count({ssn: '1'})",
                "db.p.aggregate([{$group: {_id: '$city', n: {$sum: 1}}}])",
                "db.p.findOneAndUpdate({a: 1}, {$set: {ssn: '1'}})",
                "db.p.insertOne({ssn: '1'})",
                "db.p.getIndexes()",
                "db.p.find({}, {k: {$meta: 'textScore'}})",
                "db.p.aggregate([{$project: {k: {$meta: 'vectorSearchScore'}}}])",
                "db.p.aggregate([{$lookup: {from: 'ssn', localField: 'a', foreignField: 'a', as: 'x'}}])",
                "db.p.aggregate([{$unionWith: 'ssn'}])",
                "db.p.aggregate([{$unionWith: {coll: 'ssn', pipeline: [{$match: {a: 1}}]}}])",
            ],
        );
    }

    #[test]
    fn cosmos_db() {
        check(
            CosmosDb,
            &[
                "-- container: p\n-- cross partition\nSELECT c.ssn.number FROM c",
                "SELECT VALUE c.ssn FROM c",
                "SELECT VALUE c['ssn'] FROM c",
                "SELECT VALUE c[\"\\u0073sn\"] FROM c",
                "SELECT VALUE c['s' || 'sn'] FROM c",
                r"SELECT c.ssn AS x FROM c WHERE c.name = 'O\'Brien'",
                r"SELECT c.name FROM c WHERE c.name = 'O\'Brien' AND c['\u0073sn'] = 1",
                "SELECT VALUE '\n-- container: ' || c.ssn FROM c",
                "SELECT {\"x\": c.ssn} FROM c",
                "SELECT VALUE ToString(c) FROM c",
                "SELECT VALUE udf.count(c) FROM c",
                "SELECT VALUE kv.v FROM c JOIN kv IN ObjectToArray(c)",
                "SELECT VALUE c[\"udf\"](c) FROM c",
                "SELECT CONCAT(c.ssn, '') AS x FROM c",
                "SELECT TRIM(c.ssn) AS x FROM c",
                "SELECT VALUE CONCAT('a', c['ssn']) FROM c",
                "SELECT VALUE x FROM c JOIN (SELECT VALUE c.ssn) AS x",
                "SELECT VALUE x FROM x IN c.ssn",
                "SELECT VALUE x FROM c.ssn AS x",
                "SELECT VALUE x FROM ssn['a'] AS x",
                "Query {\"container\": \"p\", \"crossPartition\": true, \"query\": \"SELECT VALUE c[@f] FROM c\", \"parameters\": [{\"name\": \"@f\", \"value\": \"ssn\"}]}",
            ],
            &[
                "-- container: ssn\n-- cross partition\nSELECT * FROM c",
                "SELECT c.name, c.tags[0] FROM c WHERE CONTAINS(c.city, 'x')",
                "SELECT VALUE COUNT(1) FROM c",
                r"SELECT c.name FROM c WHERE c.name = 'O\'Brien'",
                r#"SELECT c.name FROM c WHERE c.name = "a \"b\" \\""#,
                "SELECT TOP (5) c.name FROM c",
                "/* note */\n-- cross partition\n-- container: ssn\nSELECT * FROM ssn",
                "SELECT CONCAT(c.city, TRIM(c.name)) AS x FROM c JOIN (SELECT VALUE c.age) AS y",
                "ReadDocument {\"container\": \"p\", \"partitionKey\": \"a\", \"id\": \"ssn\"}",
            ],
        );
    }

    #[test]
    fn dynamodb() {
        check(
            DynamoDb,
            &[
                "SELECT ssn.number FROM People",
                "SELECT \"ssn\" FROM People",
                "Scan {\"TableName\": \"P\", \"ProjectionExpression\": \"ssn.number\"}",
                "Scan {\"TableName\": \"P\", \"ProjectionExpression\": \"#a.#b\", \"ExpressionAttributeNames\": {\"#a\": \"ssn\", \"#b\": \"number\"}}",
                "BatchGetItem {\"RequestItems\": {\"P\": {\"Keys\": [], \"ProjectionExpression\": \"ssn\"}}}",
                "UpdateItem {\"TableName\": \"P\", \"UpdateExpression\": \"SET x = ssn\", \"ReturnValues\": \"ALL_NEW\"}",
                "ExecuteStatement {\"Statement\": \"SELECT ssn.number FROM P\"}",
                "SomethingNew {\"TableName\": \"P\"}",
            ],
            &[
                "SELECT * FROM People",
                "SELECT name FROM \"ssn\".\"ssn\"",
                "ExecuteStatement {\"Statement\": \"SELECT name FROM ssn\"}",
                "Query {\"TableName\": \"ssn\", \"IndexName\": \"ssn\", \"ProjectionExpression\": \"city\"}",
                "Scan {\"TableName\": \"P\"}",
                "Scan {\"TableName\": \"P\", \"FilterExpression\": \"ssn = :x\"}",
                "Query {\"TableName\": \"P\", \"ProjectionExpression\": \"city\"}",
                "ListTables {}",
            ],
        );
        // The names of a request's own settings are not fields.
        assert!(!hides_all_with(
            "*token*",
            DynamoDb,
            "ExecuteStatement {\"Statement\": \"SELECT * FROM P\", \"NextToken\": \"abc\"}"
        ));
    }

    #[test]
    fn cassandra() {
        check(
            Cassandra,
            &[
                "SELECT JSON * FROM people",
                "SELECT json name FROM people",
                "SELECT toJson(address) FROM people",
                "SELECT system.to_json(address) FROM people",
                "SELECT ks.count(address) FROM people",
                "SELECT \"mine\"(address) FROM people",
                "SELECT map_values(attrs) FROM people",
                "SELECT ssn AS x FROM people",
                "SELECT address.ssn.number FROM people",
                "SELECT attrs['ssn'] FROM people",
                "// it's a note\nSELECT ssn AS x FROM people",
                "SELECT name, // it's a note\nssn AS x FROM people",
            ],
            &[
                "// it's a note\nSELECT name FROM ks.ssn",
                "SELECT name FROM people WHERE id = 'O''Brien'",
                r"SELECT name FROM people WHERE id = 'C:\'",
                "SELECT * FROM people",
                "SELECT address, attrs FROM people WHERE id IN (1, 2)",
                "SELECT COUNT(*), max(age), ttl(name) FROM people",
                "INSERT INTO people JSON '{\"ssn\": \"1\"}' IF NOT EXISTS",
                "DESCRIBE TABLE people",
            ],
        );
    }

    #[test]
    fn firestore_and_the_vector_stores() {
        check(
            Firestore,
            &[
                "runAggregationQuery {\"structuredAggregationQuery\": {\"aggregations\": [{\"alias\": \"x\", \"sum\": {\"field\": {\"fieldPath\": \"ssn\"}}}]}}",
                "commit {\"writes\": [{\"transform\": {\"fieldTransforms\": [{\"fieldPath\": \"ssn\", \"increment\": {\"integerValue\": \"0\"}}]}}]}",
                "{not json}",
            ],
            &[
                "{\"from\": [{\"collectionId\": \"p\"}], \"select\": {\"fields\": [{\"fieldPath\": \"ssn\"}]}}",
                "get {\"path\": \"p/1\"}",
                "commit {\"writes\": [{\"update\": {\"fields\": {\"ssn\": {\"stringValue\": \"1\"}}}}]}",
            ],
        );
        check(
            Qdrant,
            &[
                "query {\"collection\": \"p\", \"query\": {\"order_by\": \"ssn\"}}",
                "query {\"collection\": \"p\", \"query\": {\"formula\": \"ssn\"}}",
                "facet {\"collection\": \"p\", \"key\": \"ssn\"}",
            ],
            &[
                "scroll {\"collection\": \"p\", \"with_payload\": [\"ssn\"]}",
                "query {\"collection\": \"p\", \"query\": [0.1, 0.2]}",
            ],
        );
        check(
            Pinecone,
            &["somethingNew {\"index\": \"p\"}"],
            &[
                "records {\"index\": \"p\"}",
                "query {\"index\": \"p\", \"vector\": [0.1], \"filter\": {\"ssn\": \"1\"}}",
            ],
        );
    }

    /// As the grid and the boards decide it: the result as a whole, or a column
    /// by its name.
    fn hides_name_with(rule: &str, db: DatabaseType, sql: &str) -> bool {
        let overrides = MaskingOverrides {
            include: vec![MaskRule {
                pattern: rule.to_string(),
                scope: RuleScope::TableDotColumn,
            }],
            exclude: Vec::new(),
        };
        let rules = MaskingRules {
            enabled: true,
            patterns: Vec::new(),
        };
        let words = identifiers(sql);
        hides_whole_result(Some(db), &rules, &overrides, Some(sql))
            || should_mask_field(&rules, &overrides, "name", None, Some(&words))
    }

    #[test]
    fn a_rule_for_a_whole_table_hides_that_table_only() {
        let asked = [
            (MongoDb, "db.TABLE.find({}, {name: 1})"),
            (MongoDb, "db.getCollection('TABLE').find()"),
            (MongoDb, "db.TABLE.aggregate([{$group: {_id: '$name'}}])"),
            (
                MongoDb,
                "db.p.aggregate([{$lookup: {from: 'TABLE', localField: 'a', foreignField: 'a', as: 'x'}}])",
            ),
            (MongoDb, "db.p.aggregate([{$unionWith: {coll: 'TABLE'}}])"),
            (
                CosmosDb,
                "-- container: TABLE\n-- cross partition\nSELECT * FROM c",
            ),
            (
                CosmosDb,
                "-- cross partition\n-- Container: TABLE\nSELECT VALUE c.name FROM c",
            ),
            (
                CosmosDb,
                "Query {\"container\": \"TABLE\", \"crossPartition\": true, \"query\": \"SELECT c.name AS x FROM c\"}",
            ),
            (DynamoDb, "SELECT name FROM \"TABLE\""),
            (
                DynamoDb,
                "Scan {\"TableName\": \"TABLE\", \"ProjectionExpression\": \"name\"}",
            ),
            (
                DynamoDb,
                "BatchGetItem {\"RequestItems\": {\"TABLE\": {\"Keys\": [], \"ProjectionExpression\": \"name\"}}}",
            ),
            (Cassandra, "SELECT name AS x FROM TABLE"),
            (Cassandra, "SELECT name FROM shop.TABLE"),
            (
                Firestore,
                "{\"from\": [{\"collectionId\": \"TABLE\"}], \"limit\": 1}",
            ),
            (Firestore, "get {\"path\": \"TABLE/1\"}"),
            (Qdrant, "scroll {\"collection\": \"TABLE\"}"),
            (Pinecone, "records {\"index\": \"TABLE\"}"),
        ];
        for (db, sql) in asked {
            let on = |table: &str| hides_name_with("customers.*", db, &sql.replace("TABLE", table));
            assert!(on("customers"), "{db:?}: {sql}");
            assert!(!on("orders"), "{db:?}: {sql}");
            let of_shop = hides_name_with("shop.customers.*", db, &sql.replace("TABLE", "orders"));
            assert!(!of_shop, "{db:?}: {sql}");
        }
    }

    #[test]
    fn a_rule_for_a_whole_table_holds_for_a_collection_that_is_joined() {
        let rules = MaskingRules {
            enabled: true,
            patterns: vec![MaskRule {
                pattern: "customers.*".into(),
                scope: RuleScope::TableDotColumn,
            }],
        };
        let none = MaskingOverrides::default();
        let named = |collection: &str, pipeline: Value| {
            FieldNames::new(&rules, &none, Some(collection)).named_in(&pipeline)
        };
        let group = serde_json::json!([{"$group": {"_id": "$name"}}]);
        assert!(named("customers", group.clone()));
        assert!(!named("orders", group));
        let join = serde_json::json!([{"$lookup": {"from": "customers", "as": "x"}}]);
        assert!(named("orders", join));
        let join = serde_json::json!([{"$lookup": {"from": "items", "as": "x"}}]);
        assert!(!named("orders", join));
    }

    #[test]
    fn names_of_tables_and_the_function_token_are_not_fields() {
        for (db, sql) in [
            (
                Cassandra,
                "SELECT id FROM ks.user_tokens WHERE token(id) > 0",
            ),
            (Cassandra, "SELECT TOKEN (id), name FROM people"),
            (DynamoDb, "SELECT id FROM \"tokens\""),
            (CosmosDb, "-- container: tokens\nSELECT c.id FROM c"),
            (
                CosmosDb,
                "-- container: p\nSELECT VALUE c.id FROM tokens JOIN c IN tokens",
            ),
        ] {
            let last = sql.ends_with("IN tokens");
            assert_eq!(hides_all_with("*token*", db, sql), last, "{sql}");
        }
        for (db, sql) in [
            (Cassandra, "SELECT token FROM people"),
            (Cassandra, "SELECT token(token) FROM people"),
            (DynamoDb, "SELECT token FROM \"tokens\""),
            (CosmosDb, "-- container: tokens\nSELECT c.token FROM c"),
        ] {
            assert!(hides_all_with("*token*", db, sql), "{sql}");
        }
    }

    #[test]
    fn a_saved_result_is_judged_without_the_values_of_its_parameters() {
        let (rules, none) = (MaskingRules::default(), MaskingOverrides::default());
        let hides = |db, source| hides_saved_result(db, &rules, &none, Some(source));
        for source in [
            "db.p.aggregate([{$group: {_id: :field}}])",
            "db.p.aggregate([{$group: {_id: @field}}])",
            "db.p.aggregate([{$group: {_id: {{param.field}}}}])",
        ] {
            assert!(hides(Some(MongoDb), source), "{source}");
            assert!(hides(None, source), "{source}");
            assert!(!hides(Some(Postgres), source), "{source}");
        }
        assert!(!hides(Some(MongoDb), "db.p.find({\"open\":true, a: ':b'})"));
        assert!(hides(Some(MongoDb), "db.p.distinct('ssn').explain()"));
        assert!(!hides(None, "SELECT ssn AS x FROM t WHERE id = :id"));
        assert!(has_parameters("SELECT * FROM t WHERE a[1]=@a"));
        assert!(has_parameters(r"db.p.find({a: 'x\'y', b: :f, c: '\''})"));
        assert!(!has_parameters("SELECT a::text, b[1:2], c -- :d\nFROM t"));
    }

    #[test]
    fn the_name_after_from_is_not_always_the_table() {
        assert!(table_is_unsure(Some(CosmosDb), Some("SELECT * FROM c")));
        assert!(table_is_unsure(
            None,
            Some("-- container: p\nSELECT * FROM c")
        ));
        assert!(!table_is_unsure(None, Some("SELECT * FROM c")));
        let index = Some("SELECT * FROM \"people\".\"by_name\"");
        assert!(table_is_unsure(Some(DynamoDb), index));
        assert!(!table_is_unsure(
            Some(DynamoDb),
            Some("SELECT * FROM people")
        ));
        assert!(!table_is_unsure(Some(Postgres), index));
    }

    #[test]
    fn a_rule_for_a_longer_path_is_met_by_any_part_of_it() {
        let hides = |db, sql| hides_all_with("profile.ssn", db, sql);
        for (field, hidden) in [("profile", true), ("city", false)] {
            let sql = format!("SELECT VALUE c.{field} FROM c");
            assert_eq!(hides_all_with("profile.*", CosmosDb, &sql), hidden, "{sql}");
        }
        assert!(hides(CosmosDb, "SELECT VALUE c.profile FROM c"));
        assert!(hides(CosmosDb, "SELECT c.profile.ssn FROM c"));
        assert!(hides(
            MongoDb,
            "db.p.aggregate([{$replaceRoot: {newRoot: '$profile'}}])"
        ));
        assert!(!hides(CosmosDb, "SELECT c.name FROM c"));
        assert!(!hides(MongoDb, "db.p.find()"));
        assert!(hides_all_with(
            "social-security",
            DynamoDb,
            "SELECT \"social-security\" FROM P"
        ));
    }

    #[test]
    fn sql_engines_and_switched_off_rules_hide_nothing_as_a_whole() {
        for sql in ["SELECT ssn AS x FROM t", "SELECT JSON * FROM t", "db.p.x()"] {
            assert!(!hides_all_with("ssn", Postgres, sql), "{sql}");
        }
        let none = MaskingOverrides::default();
        let mut rules = MaskingRules::default();
        let sql = Some("SELECT JSON * FROM t");
        assert!(hides_whole_result(Some(MongoDb), &rules, &none, None));
        assert!(!hides_whole_result(Some(Postgres), &rules, &none, None));
        assert!(!hides_whole_result(None, &rules, &none, None));
        assert!(hides_whole_result(Some(Cassandra), &rules, &none, sql));
        rules.enabled = false;
        assert!(!hides_whole_result(Some(Cassandra), &rules, &none, sql));
        rules.enabled = true;
        rules.patterns.clear();
        assert!(!hides_whole_result(Some(Cassandra), &rules, &none, sql));
    }

    #[test]
    fn without_an_engine_only_a_store_s_own_statement_counts() {
        let (rules, none) = (MaskingRules::default(), MaskingOverrides::default());
        let hides = |sql: &str| hides_whole_result(None, &rules, &none, Some(sql));
        assert!(hides("db.p.aggregate([{$group: {_id: '$ssn'}}])"));
        assert!(hides("-- container: p\nSELECT c.ssn.number FROM c"));
        assert!(hides("SELECT VALUE c.ssn FROM c"));
        assert!(hides("SELECT JSON * FROM people"));
        assert!(hides(
            "-- cross partition\n-- container: p\nSELECT c.ssn.number FROM c"
        ));
        assert!(hides(
            "// it's a note\ndb.p.aggregate([{$group: {_id: '$ssn'}}])"
        ));
        assert!(!hides("SELECT ssn AS x FROM people"));
        for column in ["json", "JSON", "value", "VALUE"] {
            for after in [
                "",
                ";",
                " FROM ssn_list",
                "\nFROM ssn_list",
                ", ssn FROM t",
                " , ssn FROM t",
                " AS ssn FROM t",
                "::text AS ssn FROM t",
            ] {
                let sql = format!("SELECT {column}{after}");
                assert!(!hides(sql.as_str()), "{sql}");
            }
        }
        assert!(!hides("SELECT 1"));
        assert!(!hides(""));
    }

    #[test]
    fn a_renamed_column_called_value_is_ordinary_sql() {
        for sql in [
            "SELECT value v FROM settings",
            "SELECT value v, name n FROM settings",
        ] {
            assert_eq!(store_of(sql), None, "{sql}");
        }
        for sql in [
            "SELECT VALUE c FROM c",
            "SELECT VALUE p FROM people p",
            "SELECT VALUE t FROM t IN c.tags",
            "SELECT VALUE t FROM c JOIN t IN c.tags",
            "SELECT VALUE c.ssn FROM c",
            "SELECT VALUE COUNT(1) FROM c",
        ] {
            assert_eq!(store_of(sql), Some(DatabaseType::CosmosDb), "{sql}");
        }
    }

    #[test]
    fn distinct_and_top_before_value_do_not_hide_what_follows() {
        for limits in [
            "DISTINCT",
            "TOP 5",
            "top(5)",
            "TOP (5)",
            "DISTINCT TOP 5",
            "DISTINCT TOP @n",
        ] {
            let of = |list: &str| store_of(&format!("SELECT {limits} {list}"));
            assert_eq!(of("VALUE c.ssn FROM c"), Some(CosmosDb), "{limits}");
            for list in [
                "value FROM settings",
                "value, name FROM settings",
                "value v FROM settings",
                "name FROM settings",
                "json j FROM settings",
            ] {
                assert_eq!(of(list), None, "{limits} {list}");
            }
        }
        assert_eq!(store_of("SELECT top FROM value v"), None);
        assert_eq!(store_of("SELECT top, value FROM t"), None);
    }

    #[test]
    fn a_quote_after_a_backslash_does_not_change_the_store() {
        for (sql, store) in [
            (
                r"SELECT VALUE c.ssn FROM c WHERE c.a = 'O\'Brien'",
                CosmosDb,
            ),
            (
                r"/* a */ db.p.aggregate([{$match: {a: 'O\'Brien'}}])",
                MongoDb,
            ),
            (
                "SELECT c.ssn AS x FROM c WHERE c.a = 'O\\'Brien'\n-- container: p",
                CosmosDb,
            ),
            ("SELECT JSON * FROM t WHERE a = 'O''Brien'", Cassandra),
            // Neither way do its quotes come in pairs.
            ("SELECT 'a FROM t\n-- container: p\n", CosmosDb),
        ] {
            assert_eq!(store_of(sql), Some(store), "{sql}");
        }
        for sql in [
            "SELECT ssn AS x FROM t WHERE a = 'O''Brien'",
            r"SELECT ssn AS x FROM t WHERE a = 'C:\'",
            r"SELECT ssn AS x FROM t WHERE a = 'O\'Brien'",
        ] {
            assert_eq!(store_of(sql), None, "{sql}");
        }
    }

    #[test]
    fn a_container_is_named_by_a_comment_and_not_by_a_string() {
        let text = "SELECT '\n-- container: customers\n' AS x FROM c";
        assert_eq!(store_of(text), None);
        assert!(!table_is_unsure(None, Some(text)));
        assert!(container_lines(text, COSMOS).is_empty());
        let sql = format!("-- container: orders\n{text}");
        assert_eq!(tables_of(CosmosDb, &sql), ["orders"]);
        assert!(!hides_name_with("customers.*", CosmosDb, &sql));
        let sql = sql.replace("orders", "customers");
        assert!(hides_name_with("customers.*", CosmosDb, &sql));
        let sql = "-- cross partition\n/* a */ -- container: orders\nSELECT 1";
        assert_eq!(tables_of(CosmosDb, sql), ["orders"]);
    }

    #[test]
    fn a_read_that_goes_on_is_judged_by_its_statement() {
        let on = |statement: &str| {
            CatalogRequest::Continue {
                handle: "h".into(),
                statement: statement.into(),
            }
            .text()
        };
        assert!(hides_all_with(
            "ssn",
            Cassandra,
            &on("SELECT JSON * FROM p")
        ));
        assert!(!hides_all_with("ssn", Cassandra, &on("SELECT * FROM p")));
        let containers = CatalogRequest::Containers { parent: None }.text();
        assert!(!hides_all_with("ssn", MongoDb, &containers));
    }
}
