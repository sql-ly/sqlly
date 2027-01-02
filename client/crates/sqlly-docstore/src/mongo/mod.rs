//! MongoDB through the official driver.
//!
//! Statements are read by [`sqlly_lang::docstore::mongo`] and sent as
//! database commands, so what was judged is exactly what runs.

mod bson_json;
mod options;

use std::collections::VecDeque;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use async_trait::async_trait;
use mongodb::bson::Document;
use mongodb::error::ErrorKind;
use mongodb::options::SelectionCriteria;
use mongodb::{Client, Cursor, Database};
use serde_json::{Map, Value, json};
use sqlly_core::ConnectionProfile;
use sqlly_lang::docstore::mongo::{
    Command, CommandEffect, Shape, Statement, command_effect, parse,
};
use tokio_util::sync::CancellationToken;

use crate::{Container, DocStore, Effect, Page, StoreError};
use bson_json::{from_document, to_document};

/// Results whose next page may still be asked for. The server keeps a cursor
/// for each, so the oldest goes first.
const MAX_OPEN_CURSORS: usize = 8;
/// BSON read into one page before it is cut short: a document may be 16 MB.
const MAX_PAGE_BYTES: usize = 16 * 1024 * 1024;

pub async fn open(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<Box<dyn DocStore>, StoreError> {
    let secret = password.unwrap_or_default().to_string();
    let options = options::client_options(profile, password).await?;
    let client = Client::with_options(options).map_err(|error| store_error(&error, &secret))?;
    Ok(Box::new(MongoStore {
        client,
        secret,
        max_time: profile.statement_timeout(),
        cursors: Mutex::default(),
    }))
}

struct MongoStore {
    client: Client,
    /// Only to keep it out of error text.
    secret: String,
    max_time: Option<Duration>,
    cursors: Mutex<Cursors>,
}

#[derive(Default)]
struct Cursors {
    last: u64,
    open: VecDeque<(String, Cursor<Document>)>,
}

impl Cursors {
    fn keep(&mut self, cursor: Cursor<Document>) -> String {
        self.last += 1;
        let token = self.last.to_string();
        self.open.push_back((token.clone(), cursor));
        if self.open.len() > MAX_OPEN_CURSORS {
            self.open.pop_front();
        }
        token
    }

    fn take(&mut self, token: &str) -> Option<Cursor<Document>> {
        let at = self.open.iter().position(|(kept, _)| kept == token)?;
        self.open.remove(at).map(|(_, cursor)| cursor)
    }
}

impl MongoStore {
    /// Wait for the server, unless the user stops first. Dropping the request
    /// closes its connection, which ends the operation on the server.
    async fn wait<T>(
        &self,
        cancel: &CancellationToken,
        work: impl Future<Output = mongodb::error::Result<T>> + Send,
    ) -> Result<T, StoreError> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(StoreError::Cancelled),
            done = work => done.map_err(|error| store_error(&error, &self.secret)),
        }
    }

    async fn reply(
        &self,
        database: &Database,
        body: Map<String, Value>,
        prefer: Option<SelectionCriteria>,
        cancel: &CancellationToken,
    ) -> Result<Map<String, Value>, StoreError> {
        let mut request = database.run_command(to_document(body)?);
        if let Some(prefer) = prefer {
            request = request.selection_criteria(prefer);
        }
        let reply = self.wait(cancel, async move { request.await }).await?;
        let mut reply = from_document(reply);
        reply.retain(|key, _| !key.starts_with('$') && key != "operationTime");
        match write_error(&reply) {
            Some(error) => Err(StoreError::Failed(error)),
            None => Ok(reply),
        }
    }

    async fn page(
        &self,
        mut cursor: Cursor<Document>,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Page, StoreError> {
        let mut documents = Vec::new();
        let mut bytes = 0;
        while documents.len() < limit.max(1) && bytes < MAX_PAGE_BYTES {
            if !self.wait(cancel, cursor.advance()).await? {
                return Ok(Page {
                    documents,
                    ..Page::default()
                });
            }
            bytes += cursor.current().as_bytes().len();
            let document = cursor
                .deserialize_current()
                .map_err(|error| store_error(&error, &self.secret))?;
            documents.push(Value::Object(from_document(document)));
        }
        let next = cursor
            .has_next()
            .then(|| self.cursors.lock().expect("cursors poisoned").keep(cursor));
        Ok(Page {
            documents,
            next,
            cost: None,
        })
    }

    async fn command(
        &self,
        database: Option<&str>,
        command: Command,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Page, StoreError> {
        let Command {
            database: named,
            mut body,
            shape,
        } = command;
        let Some(name) = named.as_deref().or(database).filter(|n| !n.is_empty()) else {
            return Err(StoreError::Failed(
                "no database is selected; run \"use <database>\" first or name one in the connection"
                    .to_string(),
            ));
        };
        let database = self.client.database(name);
        set_limits(&mut body, limit, self.max_time);
        set_concerns(
            &mut body,
            concern(self.client.read_concern()),
            concern(self.client.write_concern()),
        );
        let prefer = reads_data(&body)
            .then(|| self.client.selection_criteria().cloned())
            .flatten();
        let documents = match shape {
            Shape::Cursor | Shape::Count => {
                let mut request = database.run_cursor_command(to_document(body)?);
                if let Some(prefer) = prefer {
                    request = request.selection_criteria(prefer);
                }
                let cursor = self.wait(cancel, async move { request.await }).await?;
                let mut page = self.page(cursor, limit, cancel).await?;
                if shape == Shape::Count {
                    // The group stage gives nothing for an empty collection.
                    let count = page.documents.first().and_then(|d| d.get("n")).cloned();
                    page.documents = vec![count.unwrap_or_else(|| Value::from(0))];
                    page.next = None;
                }
                return Ok(page);
            }
            Shape::Reply => {
                vec![Value::Object(
                    self.reply(&database, body, prefer, cancel).await?,
                )]
            }
            Shape::Distinct => {
                let field = body.get("key").and_then(Value::as_str).map(str::to_string);
                let mut reply = self.reply(&database, body, prefer, cancel).await?;
                under_their_field(&field.unwrap_or_default(), reply.shift_remove("values"))
            }
            Shape::Field(field) => {
                let mut reply = self.reply(&database, body, prefer, cancel).await?;
                match reply.shift_remove(field) {
                    Some(Value::Array(items)) => items,
                    Some(Value::Null) => Vec::new(),
                    Some(value) => vec![value],
                    None => vec![Value::Object(reply)],
                }
            }
        };
        Ok(Page {
            documents,
            ..Page::default()
        })
    }
}

/// The values `distinct` found, each as a document that names the field it is
/// from: masking goes by that name.
fn under_their_field(field: &str, values: Option<Value>) -> Vec<Value> {
    let values = match values {
        Some(Value::Array(values)) => values,
        _ => Vec::new(),
    };
    values
        .into_iter()
        .map(|value| Value::Object(Map::from_iter([(field.to_string(), value)])))
        .collect()
}

/// The connection's time limit, and a first batch no larger than the page,
/// where the statement does not say otherwise.
fn set_limits(body: &mut Map<String, Value>, limit: usize, max_time: Option<Duration>) {
    let name = body.keys().next().cloned().unwrap_or_default();
    if !matches!(
        name.as_str(),
        "find" | "aggregate" | "count" | "distinct" | "explain"
    ) {
        return;
    }
    // The server ignores a limit on the command inside an explain.
    let explained = body
        .get("explain")
        .and_then(|inner| inner.get("maxTimeMS"))
        .cloned();
    let own = max_time.map(|limit| {
        // The server takes no more than a 32-bit number.
        Value::from(i32::try_from(limit.as_millis()).unwrap_or(i32::MAX))
    });
    if let Some(ms) = explained.or(own) {
        body.entry("maxTimeMS").or_insert(ms);
    }
    let batch = Value::from(limit.clamp(1, 1000));
    match name.as_str() {
        // With `singleBatch` the server closes the cursor after the first
        // batch, so a smaller one would lose the rest.
        "find" if body.get("singleBatch") != Some(&Value::Bool(true)) => {
            body.entry("batchSize").or_insert(batch);
        }
        "aggregate" => {
            if let Some(cursor) = body.get_mut("cursor").and_then(Value::as_object_mut) {
                cursor.entry("batchSize").or_insert(batch);
            }
        }
        _ => {}
    }
}

/// Commands that take the connection's read preference and read concern.
fn reads_data(body: &Map<String, Value>) -> bool {
    let name = body.keys().next().map(String::as_str).unwrap_or_default();
    matches!(
        name,
        "find" | "aggregate" | "count" | "distinct" | "explain"
    ) && command_effect(body) == CommandEffect::Read
}

/// The read or write concern of the connection string, if it names one.
fn concern<T: serde::Serialize>(concern: Option<&T>) -> Option<Value> {
    serde_json::to_value(concern?)
        .ok()
        .filter(|value| value.as_object().is_some_and(|map| !map.is_empty()))
}

/// The driver sends a command as it is, without what the connection string
/// says about reads and writes, so it is put in here.
fn set_concerns(body: &mut Map<String, Value>, read: Option<Value>, write: Option<Value>) {
    let name = body.keys().next().cloned().unwrap_or_default();
    let (key, value) = if name != "explain" && reads_data(body) {
        ("readConcern", read)
    } else if matches!(
        name.as_str(),
        "insert"
            | "update"
            | "delete"
            | "findAndModify"
            | "findandmodify"
            | "aggregate"
            | "create"
            | "createIndexes"
            | "collMod"
            | "drop"
            | "dropIndexes"
            | "dropDatabase"
            | "renameCollection"
    ) {
        ("writeConcern", write)
    } else {
        return;
    };
    if let Some(value) = value {
        body.entry(key).or_insert(value);
    }
}

#[async_trait]
impl DocStore for MongoStore {
    async fn containers(
        &self,
        parent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Container>, StoreError> {
        let Some(parent) = parent else {
            let body = json!({"listDatabases": 1, "nameOnly": true, "authorizedDatabases": true});
            let reply = self
                .reply(&self.client.database("admin"), object(body), None, cancel)
                .await?;
            return Ok(named(reply.get("databases"), None));
        };
        let body = json!({
            "listCollections": 1, "nameOnly": true, "authorizedCollections": true
        });
        let command = to_document(object(body))?;
        let database = self.client.database(parent);
        let mut cursor = self
            .wait(cancel, async { database.run_cursor_command(command).await })
            .await?;
        let mut found = Vec::new();
        while self.wait(cancel, cursor.advance()).await? {
            let entry = cursor
                .deserialize_current()
                .map_err(|error| store_error(&error, &self.secret))?;
            found.push(Value::Object(from_document(entry)));
        }
        Ok(named(Some(&Value::Array(found)), Some(parent)))
    }

    fn effect(&self, statement: &str) -> Effect {
        effect(statement)
    }

    async fn run(
        &self,
        database: Option<&str>,
        statement: &str,
        page: Option<&str>,
        limit: usize,
        allow_writes: bool,
        cancel: &CancellationToken,
    ) -> Result<Page, StoreError> {
        let command = match parse(statement, database) {
            Ok(Statement::Run(command)) => command,
            Ok(Statement::Use(_)) => return Ok(Page::default()),
            Err(error) => {
                let line = statement[..error.offset].matches('\n').count() + 1;
                return Err(StoreError::Failed(if line > 1 {
                    format!("{} (line {line} of the statement)", error.message)
                } else {
                    error.message
                }));
            }
        };
        if let CommandEffect::Write(name) = command_effect(&command.body)
            && !allow_writes
        {
            return Err(StoreError::NotAllowed(format!(
                "this connection only reads, and {name} is not known to be a read"
            )));
        }
        let Some(token) = page else {
            return self.command(database, command, limit, cancel).await;
        };
        let kept = self.cursors.lock().expect("cursors poisoned").take(token);
        match kept {
            Some(cursor) => self.page(cursor, limit, cancel).await,
            None => Err(StoreError::Failed(
                "the rest of this result is no longer open; run it again".to_string(),
            )),
        }
    }
}

fn effect(statement: &str) -> Effect {
    // The name is only wanted by renameCollection, which is a write anyway.
    match parse(statement, Some("admin")) {
        Ok(Statement::Use(_)) => Effect::Read,
        Ok(Statement::Run(command)) if command_effect(&command.body) == CommandEffect::Read => {
            Effect::Read
        }
        _ => Effect::Write,
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

/// Databases, or collections in `parent`, by name. MongoDB's own
/// `system.` collections stay out of the way of the user's.
fn named(entries: Option<&Value>, parent: Option<&str>) -> Vec<Container> {
    let mut found: Vec<Container> = entries
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let text = |key: &str| entry.get(key).and_then(Value::as_str);
            let name = text("name")?;
            Some(Container {
                name: name.to_string(),
                parent: parent.map(str::to_string),
                kind: match parent {
                    None => "database",
                    Some(_) => text("type").unwrap_or("collection"),
                }
                .to_string(),
            })
        })
        .filter(|c| parent.is_none() || !c.name.starts_with("system."))
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// A write command succeeds as a command even when its changes failed.
fn write_error(reply: &Map<String, Value>) -> Option<String> {
    let message = |error: &Value| {
        error
            .get("errmsg")
            .and_then(Value::as_str)
            .unwrap_or("the change failed")
            .to_string()
    };
    if let Some(errors) = reply.get("writeErrors").and_then(Value::as_array)
        && let Some(first) = errors.first()
    {
        let done = reply.get("n").and_then(Value::as_i64).unwrap_or(0);
        let more = match errors.len() {
            1 => String::new(),
            n => format!(" ({} more errors)", n - 1),
        };
        return Some(format!(
            "{}{more}. {done} documents had been changed.",
            message(first)
        ));
    }
    reply.get("writeConcernError").map(|error| {
        format!(
            "the change was made, but the servers did not confirm it as asked: {}",
            message(error)
        )
    })
}

fn store_error(error: &mongodb::error::Error, secret: &str) -> StoreError {
    let clean = |text: String| {
        if secret.is_empty() {
            text
        } else {
            text.replace(secret, "…")
        }
    };
    match error.kind.as_ref() {
        ErrorKind::Authentication { message, .. } => StoreError::SignIn(clean(message.clone())),
        ErrorKind::Command(command) => by_code(command.code, clean(command.message.clone())),
        ErrorKind::ServerSelection { message, .. } => StoreError::Failed(clean(format!(
            "no server answered. Check the address, the TLS mode and, on Atlas, the IP access \
             list. {message}"
        ))),
        ErrorKind::Io(_) | ErrorKind::ConnectionPoolCleared { .. } => {
            StoreError::Lost(clean(format!("the connection was lost: {}", error.kind)))
        }
        _ => StoreError::Failed(clean(error.kind.to_string())),
    }
}

/// Codes from the server's `error_codes.yml`.
fn by_code(code: i32, message: String) -> StoreError {
    match code {
        // AuthenticationFailed
        18 => StoreError::SignIn(message),
        // Atlas has one code for all of its own refusals.
        8000 if message.contains("auth") => StoreError::SignIn(message),
        8000 if message.contains("not allowed") => StoreError::NotAllowed(message),
        // Unauthorized
        13 => StoreError::NotAllowed(message),
        // NamespaceNotFound, IndexNotFound
        26 | 27 => StoreError::NotFound(message),
        // IngressRequestRateLimitExceeded, Atlas's TooManyRequests
        462 | 429 => StoreError::Throttled(message),
        // MaxTimeMSExpired. Documents changed before that stay changed.
        50 => StoreError::Unclear(format!("stopped at the time limit: {message}")),
        // HostUnreachable, HostNotFound, NetworkTimeout, ShutdownInProgress,
        // PrimarySteppedDown, NetworkInterfaceExceededTimeLimit,
        // ExceededTimeLimit, SocketException and the three Interrupted codes.
        6 | 7 | 89 | 91 | 189 | 202 | 262 | 9001 | 11600..=11602 => StoreError::Unclear(message),
        _ => StoreError::Failed(message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn distinct_values_are_under_the_field_they_are_from() {
        let found = under_their_field("ssn", Some(json!(["1", {"number": "2"}, null])));
        assert_eq!(
            found,
            [
                json!({"ssn": "1"}),
                json!({"ssn": {"number": "2"}}),
                json!({"ssn": null})
            ]
        );
        let found = under_their_field("logins.ssn", Some(json!([1])));
        assert_eq!(found, [json!({"logins.ssn": 1})]);
        assert!(under_their_field("ssn", None).is_empty());
    }

    #[test]
    fn a_broken_connection_is_not_a_refusal() {
        let broken = std::io::Error::from(std::io::ErrorKind::ConnectionReset);
        let error = store_error(&broken.into(), "");
        assert!(matches!(error, StoreError::Lost(_)), "{error:?}");
        // The time limit, and a primary that stepped down.
        for code in [50, 189, 11602] {
            assert!(matches!(
                by_code(code, String::new()),
                StoreError::Unclear(_)
            ));
        }
        // DuplicateKey
        assert!(matches!(
            by_code(11000, String::new()),
            StoreError::Failed(_)
        ));
    }

    #[test]
    fn only_known_reads_read() {
        for text in ["use shop", "db.a.find()", "show collections"] {
            assert_eq!(effect(text), Effect::Read, "{text}");
        }
        for text in ["db.a.drop()", "db.a.frobnicate()", "", "db.a.find({a: x})"] {
            assert_eq!(effect(text), Effect::Write, "{text}");
        }
    }

    #[test]
    fn a_page_sets_its_limits_but_not_over_the_users_own() {
        let limited = |body: Value, limit| {
            let mut body = object(body);
            set_limits(&mut body, limit, Some(Duration::from_secs(3)));
            Value::Object(body)
        };
        assert_eq!(
            limited(json!({"find": "a"}), 20),
            json!({"find": "a", "maxTimeMS": 3000, "batchSize": 20})
        );
        assert_eq!(
            limited(
                json!({"aggregate": "a", "cursor": {"batchSize": 5}, "maxTimeMS": 1}),
                20
            ),
            json!({"aggregate": "a", "cursor": {"batchSize": 5}, "maxTimeMS": 1})
        );
        assert_eq!(limited(json!({"drop": "a"}), 20), json!({"drop": "a"}));
        // A smaller first batch would be the whole answer.
        assert_eq!(
            limited(json!({"find": "a", "limit": 900, "singleBatch": true}), 20),
            json!({"find": "a", "limit": 900, "singleBatch": true, "maxTimeMS": 3000})
        );
        assert_eq!(
            limited(json!({"explain": {"find": "a"}}), 1),
            json!({"explain": {"find": "a"}, "maxTimeMS": 3000})
        );
        assert_eq!(
            limited(json!({"explain": {"find": "a", "maxTimeMS": 5}}), 1)["maxTimeMS"],
            5
        );
        let mut body = object(json!({"find": "a"}));
        set_limits(&mut body, 1, Some(Duration::from_secs(u64::MAX / 1000)));
        assert_eq!(body["maxTimeMS"], i32::MAX);
    }

    #[test]
    fn the_connection_strings_concerns_reach_the_command() {
        let with = |body: Value| {
            let mut body = object(body);
            let read = mongodb::options::ReadConcern::majority();
            let write = mongodb::options::WriteConcern::builder()
                .journal(true)
                .build();
            set_concerns(&mut body, concern(Some(&read)), concern(Some(&write)));
            Value::Object(body)
        };
        let majority = json!({"level": "majority"});
        assert_eq!(with(json!({"find": "a"}))["readConcern"], majority);
        for body in [
            json!({"delete": "a"}),
            json!({"aggregate": "a", "pipeline": [{"$out": "b"}]}),
        ] {
            let body = with(body);
            assert_eq!(body["writeConcern"], json!({"j": true}));
            assert_eq!(body.get("readConcern"), None);
        }
        let own = json!({"find": "a", "readConcern": {"level": "local"}});
        assert_eq!(with(own.clone()), own);
        for body in [json!({"ping": 1}), json!({"explain": {"find": "a"}})] {
            assert_eq!(with(body.clone()), body);
        }
        assert_eq!(concern(Some(&json!({}))), None);
    }

    #[test]
    fn failed_changes_are_errors_and_say_what_was_done() {
        let error = |reply: Value| write_error(&object(reply));
        assert_eq!(error(json!({"ok": 1, "n": 2})), None);
        let text = error(json!({"n": 2, "writeErrors": [{"errmsg": "E11000 dup"}, {}]})).unwrap();
        assert!(text.contains("E11000 dup") && text.contains("1 more"));
        assert!(text.contains("2 documents had been changed"));
        assert!(
            error(json!({"n": 1, "writeConcernError": {"errmsg": "timeout"}}))
                .unwrap()
                .contains("was made")
        );
    }

    #[test]
    fn server_codes_become_the_errors_the_app_knows() {
        assert!(matches!(by_code(18, String::new()), StoreError::SignIn(_)));
        assert!(matches!(
            by_code(13, String::new()),
            StoreError::NotAllowed(_)
        ));
        assert!(matches!(
            by_code(26, String::new()),
            StoreError::NotFound(_)
        ));
        assert!(matches!(by_code(2, String::new()), StoreError::Failed(_)));
        let atlas = |text: &str| by_code(8000, text.to_string());
        assert!(matches!(
            atlas("bad auth : authentication failed"),
            StoreError::SignIn(_)
        ));
        assert!(matches!(
            atlas("user is not allowed to do action [find]"),
            StoreError::NotAllowed(_)
        ));
    }

    #[test]
    fn containers_are_sorted_and_hide_the_systems_own() {
        let entries = json!([
            {"name": "z", "type": "view"}, {"name": "system.views", "type": "collection"}, {"name": "a"}
        ]);
        let found = named(Some(&entries), Some("shop"));
        let kinds: Vec<_> = found
            .iter()
            .map(|c| (c.name.as_str(), c.kind.as_str()))
            .collect();
        assert_eq!(kinds, [("a", "collection"), ("z", "view")]);
        assert_eq!(named(None, None), []);
    }
}
