//! The page's rules without its controls: what is hidden, what may be
//! edited, and names for local tables.

use serde_json::{Map, Value};
use sqlly_core::{
    CellValue, ConnectionProfile, DatabaseType, DisplayMessage, MaskingOverrides, ResultColumn,
};
use sqlly_docstore::Container;
use sqlly_lang::docstore::mongo::plan::PlanSummary;
use sqlly_lang::docstore::mongo::{self, Statement};
use sqlly_lang::docstore::schema::{Schema, type_name};
use sqlly_services::masking::{FieldNames, MASKED, MaskingRules, should_mask_field};
use sqlly_services::query::docstore::{DocumentTable, tabulate};
use sqlly_services::tool_read::{ReadError, ToolTable};

/// The masking rules as they apply to one connection's documents.
#[derive(Clone)]
pub struct Mask {
    rules: MaskingRules,
    overrides: MaskingOverrides,
}

impl Mask {
    pub fn new(rules: MaskingRules, profile: &ConnectionProfile) -> Self {
        Self {
            rules,
            overrides: profile.masking.clone(),
        }
    }

    /// `path` as [`tabulate`](sqlly_services::query::docstore::tabulate)
    /// names a field. The rules also test what follows its last dot.
    fn hides(&self, path: &str, collection: Option<&str>) -> bool {
        should_mask_field(&self.rules, &self.overrides, path, collection, None)
    }

    /// The document with every hidden field replaced, and whether any was.
    pub fn document(&self, value: &Value, collection: Option<&str>) -> (Value, bool) {
        let mut hit = false;
        let shown = self.walk(value, "", collection, &mut hit);
        (shown, hit)
    }

    fn walk(&self, value: &Value, path: &str, collection: Option<&str>, hit: &mut bool) -> Value {
        match value {
            Value::Object(map) if type_name(value) == "document" => {
                // `$objectToArray` turns a field into its name and its value.
                let named = map
                    .get("k")
                    .and_then(Value::as_str)
                    .filter(|_| map.len() == 2);
                let shown = map.iter().map(|(key, inner)| {
                    let path = match path {
                        "" => key.clone(),
                        parent => format!("{parent}.{key}"),
                    };
                    let hidden = self.hides(&path, collection)
                        || (key == "v" && named.is_some_and(|name| self.hides(name, collection)));
                    let inner = if hidden && !inner.is_null() {
                        *hit = true;
                        Value::from(MASKED)
                    } else {
                        self.walk(inner, &path, collection, hit)
                    };
                    (key.clone(), inner)
                });
                Value::Object(shown.collect::<Map<String, Value>>())
            }
            Value::Array(items) => {
                let path = format!("{path}[]");
                Value::Array(
                    items
                        .iter()
                        .map(|item| self.walk(item, &path, collection, hit))
                        .collect(),
                )
            }
            other => other.clone(),
        }
    }

    /// Documents as rows, without what is hidden. The documents are masked
    /// before their fields become columns: a rule for `ssn` hides all that is
    /// in `ssn`, and does not match a column named `ssn.number`.
    pub fn rows(&self, documents: &[Value], collection: Option<&str>) -> DocumentTable {
        let shown: Vec<Value> = documents
            .iter()
            .map(|document| self.document(document, collection).0)
            .collect();
        let mut table = tabulate(&shown);
        self.table(&mut table, collection);
        table
    }

    /// Hide whole columns of documents laid out as rows.
    fn table(&self, table: &mut DocumentTable, collection: Option<&str>) {
        for (at, column) in table.columns.iter_mut().enumerate() {
            if !self.hides(&column.name, collection) {
                continue;
            }
            column.data_type = "string".to_string();
            for row in &mut table.rows {
                if let Some(cell) = row.get_mut(at)
                    && !matches!(cell, CellValue::Null)
                {
                    *cell = CellValue::String(MASKED.to_string());
                }
            }
        }
    }

    /// See [`FieldNames::named_in`].
    pub fn named_in(&self, value: &Value, collection: Option<&str>) -> bool {
        FieldNames::new(&self.rules, &self.overrides, collection).named_in(value)
    }

    /// `error` as it may be shown. A server quotes the value it could not
    /// use, as in "Failed to parse number", also when its field is hidden.
    pub fn error(&self, statement: &str, error: ReadError) -> Failure {
        match error {
            ReadError::Failed(_) if self.named_by(statement) => Failure::Hidden,
            other => Failure::Read(other),
        }
    }

    /// [`Self::named_in`] of a MongoDB statement.
    pub fn named_by(&self, statement: &str) -> bool {
        match mongo::parse(statement, None) {
            Ok(Statement::Run(command)) => self.named_in_command(command.body),
            _ => false,
        }
    }

    fn named_in_command(&self, mut body: Map<String, Value>) -> bool {
        let name = body.keys().next().cloned();
        match name.and_then(|name| body.remove(&name)) {
            // `explain` has the command in it.
            Some(Value::Object(inner)) => self.named_in_command(inner),
            first => {
                let collection = first.as_ref().and_then(Value::as_str);
                self.named_in(&Value::Object(body), collection)
            }
        }
    }
}

impl Mask {
    /// Whether the result of `statement` cannot be masked by name. See
    /// [`FieldNames::may_be_lost`].
    pub fn may_rename(&self, db: DatabaseType, statement: &str, collection: Option<&str>) -> bool {
        FieldNames::new(&self.rules, &self.overrides, collection).may_be_lost(db, statement)
    }
}

/// Why a request of the page failed. Its words are made when it is shown:
/// the thread that did the work does not know the app's language.
#[derive(Debug, PartialEq)]
pub enum Failure {
    Read(ReadError),
    /// From the tables on this computer.
    Local(DisplayMessage),
    /// The text could hold a hidden value.
    Hidden,
    /// Nothing to copy; `more` when reading stopped before the end.
    NoDocuments {
        more: bool,
    },
    /// Not sent, because it could not be put on the audit trail.
    NotRecorded(String),
}

impl From<ReadError> for Failure {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

impl Failure {
    pub fn worded(self) -> ReadError {
        use crate::localization::{format, message, text};
        ReadError::Failed(match self {
            Self::Read(error) => return error,
            Self::Local(words) => message(words),
            Self::Hidden => text("workbench.documents.preview_hidden"),
            Self::NoDocuments { more: true } => text("workbench.documents.none_so_far"),
            Self::NoDocuments { more: false } => text("workbench.documents.no_documents"),
            Self::NotRecorded(error) => {
                format("workbench.audit_trail.not_run", &[("error", error)])
            }
        })
    }
}

pub fn tool_table(table: DocumentTable, truncated: bool) -> ToolTable {
    ToolTable {
        columns: table.columns,
        rows: table.rows,
        truncated,
    }
}

/// Why a document cannot be edited here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Locked {
    /// Only MongoDB has an edit that can check for changes.
    Engine,
    ReadOnly,
    /// A view, or a time series.
    Kind,
    /// Hidden fields would be saved as the text that hides them.
    Masked,
}

pub fn locked(
    mongo: bool,
    writable: bool,
    container: &Container,
    has_masked: bool,
) -> Option<Locked> {
    if !mongo {
        Some(Locked::Engine)
    } else if !writable {
        Some(Locked::ReadOnly)
    } else if container.kind != "collection" {
        Some(Locked::Kind)
    } else if has_masked {
        Some(Locked::Masked)
    } else {
        None
    }
}

/// How many documents a change reached, from the store's reply. `None` when
/// the reply does not say.
pub fn reached(reply: &Value) -> Option<i64> {
    let n = reply.get("n")?;
    n.as_i64()
        .or_else(|| n.get("$numberLong")?.as_str()?.parse().ok())
}

/// A table name for `collection` that is not in `taken`, usable without
/// quotes in the local SQL.
pub fn relation_name(collection: &str, taken: &[String]) -> String {
    let mut name: String = collection
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(50)
        .collect();
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        name.insert_str(0, "c_");
    }
    let free = |name: &str| !taken.iter().any(|t| t.eq_ignore_ascii_case(name));
    if free(&name) {
        return name;
    }
    (2..)
        .map(|n| format!("{name}_{n}"))
        .find(|name| free(name))
        .unwrap_or(name)
}

fn column(name: String, data_type: &str) -> ResultColumn {
    ResultColumn {
        name,
        data_type: data_type.to_string(),
        nullable: true,
    }
}

/// The sample as rows: field, share of the documents that have it, types.
pub fn schema_table(schema: &Schema, headings: [String; 4]) -> ToolTable {
    let kinds = ["string", "double", "integer", "string"];
    ToolTable {
        columns: headings
            .into_iter()
            .zip(kinds)
            .map(|(name, kind)| column(name, kind))
            .collect(),
        rows: schema
            .fields
            .iter()
            .map(|field| {
                let share = 100.0 * field.documents as f64 / schema.documents.max(1) as f64;
                let seen: usize = field.types.iter().map(|(_, count)| count).sum();
                let types = match field.types.as_slice() {
                    [(only, _)] => only.clone(),
                    several => several
                        .iter()
                        .map(|(kind, count)| {
                            let share = 100.0 * *count as f64 / seen.max(1) as f64;
                            format!("{kind} {share:.0}%")
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                };
                vec![
                    CellValue::String(field.path.clone()),
                    CellValue::F64((share * 10.0).round() / 10.0),
                    CellValue::I64(field.documents as i64),
                    CellValue::String(types),
                ]
            })
            .collect(),
        truncated: schema.cut,
    }
}

/// One index of a collection.
#[derive(Clone, Debug, PartialEq)]
pub struct Index {
    pub name: String,
    pub keys: String,
    pub options: String,
    /// Uses since the server started counting, when it told.
    pub uses: Option<i64>,
    pub since: Option<String>,
}

pub fn indexes(list: &[Value], usage: &[Value]) -> Vec<Index> {
    let shell = |value: &Value| sqlly_lang::docstore::mongo::to_shell(value, false);
    list.iter()
        .filter_map(|entry| {
            let map = entry.as_object()?;
            let name = map.get("name")?.as_str()?.to_string();
            let options: Map<String, Value> = map
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "v" | "key" | "name" | "ns"))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            // On a sharded cluster every shard counts for itself.
            let mine: Vec<&Value> = usage
                .iter()
                .filter(|u| u.get("name").and_then(Value::as_str) == Some(name.as_str()))
                .filter_map(|u| u.get("accesses"))
                .collect();
            let uses = mine
                .iter()
                .filter_map(|a| a.get("ops"))
                .filter_map(|ops| {
                    ops.as_i64()
                        .or_else(|| ops.get("$numberLong")?.as_str()?.parse().ok())
                })
                .reduce(|a, b| a + b);
            let since = mine
                .iter()
                .filter_map(|a| a.get("since")?.get("$date")?.as_str())
                .min()
                .map(str::to_string);
            Some(Index {
                name,
                keys: map.get("key").map(shell).unwrap_or_default(),
                options: if options.is_empty() {
                    String::new()
                } else {
                    shell(&Value::Object(options))
                },
                uses,
                since,
            })
        })
        .collect()
}

pub fn index_table(indexes: &[Index], headings: [String; 5]) -> ToolTable {
    let kinds = ["string", "string", "string", "integer", "string"];
    let text = |s: &str| CellValue::String(s.to_string());
    ToolTable {
        columns: headings
            .into_iter()
            .zip(kinds)
            .map(|(name, kind)| column(name, kind))
            .collect(),
        rows: indexes
            .iter()
            .map(|index| {
                vec![
                    text(&index.name),
                    text(&index.keys),
                    text(&index.options),
                    index.uses.map_or(CellValue::Null, CellValue::I64),
                    index.since.as_deref().map_or(CellValue::Null, text),
                ]
            })
            .collect(),
        truncated: false,
    }
}

/// Documents read for each one returned, when the plan was run.
pub fn read_ratio(plan: &PlanSummary) -> Option<f64> {
    match (plan.documents_examined, plan.returned) {
        (Some(read), Some(returned)) if returned > 0 => Some(read as f64 / returned as f64),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use sqlly_core::SecretRef;

    fn mask() -> Mask {
        let profile =
            ConnectionProfile::sql_login("t", "localhost", "", SecretRef::empty_in_memory());
        Mask::new(MaskingRules::default(), &profile)
    }

    #[test]
    fn a_hidden_field_is_hidden_at_any_depth() {
        let document = json!({
            "name": "ana",
            "password": {"hash": "h", "salt": "s"},
            "logins": [{"password": "p", "at": 1}],
            "pairs": [{"k": "password", "v": "p2"}, {"k": "city", "v": "Oslo"}],
            "auth": {"password": null}
        });
        let (shown, hit) = mask().document(&document, Some("users"));
        assert!(hit);
        assert_eq!(
            shown,
            json!({
                "name": "ana",
                "password": MASKED,
                "logins": [{"password": MASKED, "at": 1}],
                "pairs": [{"k": "password", "v": MASKED}, {"k": "city", "v": "Oslo"}],
                "auth": {"password": null}
            })
        );
        let (same, hit) = mask().document(&json!({"a": {"$oid": "x"}}), None);
        assert_eq!((same, hit), (json!({"a": {"$oid": "x"}}), false));
    }

    #[test]
    fn rows_hide_the_same_fields() {
        let table = mask().rows(
            &[json!({"a": 1, "x": {"password": "p"}}), json!({"a": 2})],
            Some("users"),
        );
        assert_eq!(table.rows[0][1], CellValue::String(MASKED.into()));
        assert_eq!(table.rows[1][1], CellValue::Null);
        assert_eq!(table.rows[0][0], CellValue::I64(1));
        // What is inside a hidden field has a column name no rule matches.
        let table = mask().rows(
            &[json!({
                "password": {"hash": "h1", "salts": [{"s": "h2"}]},
                "pairs": [{"k": "password", "v": "h3"}]
            })],
            Some("users"),
        );
        let text = format!("{:?}", table.rows);
        for secret in ["h1", "h2", "h3"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    #[test]
    fn a_server_error_about_a_hidden_field_is_not_repeated() {
        let error = |statement: &str| {
            mask().error(
                statement,
                ReadError::Failed("Failed to parse 'hunter2'".into()),
            )
        };
        let shown = error("db.a.aggregate([{$project: {x: {$toInt: '$password'}}}])");
        assert_eq!(shown, Failure::Hidden);
        assert!(!shown.worded().to_string().contains("hunter2"));
        let shown = error("db.password.aggregate([{$project: {x: {$toInt: '$city'}}}])");
        assert!(shown.worded().to_string().contains("hunter2"));
    }

    #[test]
    fn a_pipeline_that_renames_a_hidden_field_is_noticed() {
        for stage in [
            json!([{"$project": {"x": "$password"}}]),
            json!([{"$group": {"_id": "$$ROOT.login.password"}}]),
            json!([{"$set": {"x": {"$getField": "password"}}}]),
            json!([{"$sort": {"password": 1}}]),
            json!([{"$project": {"x": "$password.hash"}}]),
            json!([{"$project": {"x": {"$objectToArray": "$$ROOT"}}}]),
            json!([{"$set": {"x": {"$getField": {"$concat": ["pass", "word"]}}}}]),
            json!([{"$set": {"x": {"$getField": {"field": "$name", "input": "$$ROOT"}}}}]),
        ] {
            assert!(mask().named_in(&stage, None), "{stage}");
        }
        let plain = json!([{"$set": {"x": {"$getField": {"field": {"$literal": "$price"}}}}}]);
        assert!(!mask().named_in(&plain, None));
        let mut off = mask();
        off.rules.enabled = false;
        assert!(!off.named_in(
            &json!([{"$project": {"x": {"$objectToArray": "$$ROOT"}}}]),
            None
        ));
        assert!(!mask().named_in(&json!([{"$group": {"_id": "$city"}}]), None));
    }

    #[test]
    fn a_query_that_could_rename_a_hidden_field_is_noticed() {
        let may = |db, text: &str| mask().may_rename(db, text, Some("users"));
        assert!(may(
            DatabaseType::CosmosDb,
            "SELECT {\"x\": c.password} FROM c"
        ));
        assert!(may(DatabaseType::Cassandra, "SELECT password AS x FROM t"));
        assert!(!may(DatabaseType::Cassandra, "SELECT * FROM t"));
        assert!(may(
            DatabaseType::DynamoDb,
            "Scan {\"ProjectionExpression\": \"password\"}"
        ));
        assert!(!may(
            DatabaseType::DynamoDb,
            "Scan {\"TableName\": \"users\"}"
        ));
        assert!(may(DatabaseType::Cassandra, "SELECT JSON * FROM t"));
    }

    #[test]
    fn editing_is_refused_for_the_first_reason_that_holds() {
        let container = |kind: &str| Container {
            name: "a".into(),
            parent: None,
            kind: kind.into(),
        };
        let collection = container("collection");
        assert_eq!(locked(true, true, &collection, false), None);
        assert_eq!(locked(true, true, &collection, true), Some(Locked::Masked));
        assert_eq!(
            locked(true, false, &collection, false),
            Some(Locked::ReadOnly)
        );
        assert_eq!(
            locked(true, true, &container("view"), false),
            Some(Locked::Kind)
        );
        assert_eq!(
            locked(false, true, &collection, false),
            Some(Locked::Engine)
        );
    }

    #[test]
    fn a_reply_says_what_it_reached() {
        assert_eq!(reached(&json!({"n": 0, "ok": 1.0})), Some(0));
        assert_eq!(reached(&json!({"n": {"$numberLong": "1"}})), Some(1));
        assert_eq!(reached(&json!({"ok": 1})), None);
    }

    #[test]
    fn local_table_names_are_plain_and_never_repeat() {
        let taken = vec!["orders".to_string(), "Orders_2".to_string()];
        assert_eq!(relation_name("orders", &taken), "orders_3");
        assert_eq!(relation_name("2024.orders", &[]), "c_2024_orders");
        let long = "x".repeat(200);
        for name in ["", "é", "_sqlly_x", long.as_str()] {
            let made = relation_name(name, &[]);
            assert!(
                sqlly_services::local_analytics::validate_relation_name(&made).is_ok(),
                "{made}"
            );
        }
    }

    #[test]
    fn indexes_add_up_over_shards_and_miss_nothing_they_do_not_know() {
        let list = [
            json!({"v": 2, "key": {"_id": 1}, "name": "_id_"}),
            json!({"v": 2, "key": {"a": 1, "b": -1}, "name": "ab", "unique": true}),
        ];
        let usage = [
            json!({"name": "ab", "accesses": {"ops": {"$numberLong": "2"}, "since": {"$date": "2026-01-02T00:00:00Z"}}}),
            json!({"name": "ab", "accesses": {"ops": 3, "since": {"$date": "2026-01-01T00:00:00Z"}}}),
        ];
        let found = indexes(&list, &usage);
        assert_eq!(found[0].uses, None);
        assert_eq!(found[1].uses, Some(5));
        assert_eq!(found[1].since.as_deref(), Some("2026-01-01T00:00:00Z"));
        assert_eq!(found[1].options, "{\"unique\": true}");
    }
}
