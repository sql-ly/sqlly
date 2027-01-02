//! Google Firestore over its REST API, and the Firestore emulator.
//!
//! A statement is a structured query as JSON, or an operation with its JSON:
//! `runQuery {"structuredQuery": {…}}`, `runAggregationQuery {…}`,
//! `get {"path": "users/alice"}`, `commit {"writes": […]}`.

use std::collections::BTreeSet;

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{Map, Value, json};
use sqlly_core::ConnectionProfile;
use tokio_util::sync::CancellationToken;

use crate::cloud;
use crate::shared::{
    Call, Http, Operation, Origin, Reply, gate, is_local_host, number_value, parse_json,
    parse_object, parse_operation, plain_message, read_cursor, skip_line_comments, status_error,
    until_cancelled,
};
use crate::{Container, DocStore, Effect, Page, StoreError};

const HOST: &str = "firestore.googleapis.com";
const SCOPE: &str = "https://www.googleapis.com/auth/datastore";
const DEFAULT_DATABASE: &str = "(default)";
const COST_UNIT: &str = "document reads";
const LOCAL_PORT: u16 = 8080;
const MAX_PAGE: usize = 1000;
const NAME: &str = "__name__";

/// Open the store behind `profile`. Nothing is sent yet.
pub fn open(
    profile: &ConnectionProfile,
    _password: Option<&str>,
) -> Result<Box<dyn DocStore>, StoreError> {
    let (origin, emulator) = target(profile)?;
    Ok(Box::new(Firestore {
        http: Http::new(profile, origin, !emulator)?,
        emulator,
        home: Home::of(profile.database.as_deref().unwrap_or_default())?,
        named: profile
            .database
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string(),
    }))
}

/// The statement that reads the first page of a collection. `parent` is the
/// document a subcollection belongs to, or the database.
pub fn browse_statement(parent: Option<&str>, name: &str) -> String {
    let query = json!({"from": [{"collectionId": name}]});
    match parent.filter(|parent| parent.contains('/')) {
        Some(document) => {
            format!(
                "runQuery {}",
                json!({"parent": document, "structuredQuery": query})
            )
        }
        None => query.to_string(),
    }
}

/// Whether `profile` reaches Google with this machine's own Google sign-in.
/// Anything that is not a local emulator counts as that.
pub fn uses_own_google_sign_in(profile: &ConnectionProfile) -> bool {
    !matches!(target(profile), Ok((_, true)))
}

fn target(profile: &ConnectionProfile) -> Result<(Origin, bool), StoreError> {
    if profile.server.trim().is_empty() {
        return Ok((Origin::cloud(HOST), false));
    }
    let origin = Origin::of(profile, LOCAL_PORT)?;
    if origin.host == HOST {
        Ok((Origin::cloud(HOST), false))
    } else if is_local_host(&origin.host) {
        Ok((origin, true))
    } else {
        Err(StoreError::NotAllowed(format!(
            "{} is not the Firestore endpoint or a local address, so SQLly sends it nothing",
            origin.host
        )))
    }
}

/// A project and one of its databases.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Home {
    project: String,
    database: String,
}

impl Home {
    /// Read `project` or `project/database`.
    fn of(text: &str) -> Result<Self, StoreError> {
        let text = text.trim();
        let (project, database) = text.split_once('/').unwrap_or((text, DEFAULT_DATABASE));
        let home = Self {
            project: project.to_string(),
            database: String::new(),
        }
        .with_database(database)?;
        let valid = !project.is_empty()
            && project
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b':'));
        if !valid {
            return Err(StoreError::Failed(
                "enter the Google Cloud project id, such as my-project or my-project/my-database"
                    .into(),
            ));
        }
        Ok(home)
    }

    fn with_database(&self, database: &str) -> Result<Self, StoreError> {
        let valid = database == DEFAULT_DATABASE
            || (!database.is_empty()
                && database
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        if !valid {
            return Err(StoreError::Failed(format!(
                "\"{database}\" is not a Firestore database id"
            )));
        }
        Ok(Self {
            project: self.project.clone(),
            database: database.to_string(),
        })
    }

    /// The home `database` stands for: `named`, the text this one was read
    /// from, or the id of a database in the same project.
    fn choose(&self, named: &str, database: Option<&str>) -> Result<Self, StoreError> {
        match database.map(str::trim) {
            Some(database) if database != named => self.with_database(database),
            _ => Ok(self.clone()),
        }
    }

    fn root(&self) -> String {
        format!(
            "projects/{}/databases/{}/documents",
            self.project, self.database
        )
    }

    /// The full name of a path below the root. A full name is accepted only
    /// when it is in this database.
    fn full_name(&self, path: &str) -> Result<String, StoreError> {
        let root = self.root();
        let path = path.trim_matches('/');
        if path == root || path.starts_with(&format!("{root}/")) {
            return Ok(path.to_string());
        }
        if path.starts_with("projects/") {
            return Err(StoreError::NotAllowed(format!(
                "{path} is in another project or database than this connection"
            )));
        }
        Ok(if path.is_empty() {
            root
        } else {
            format!("{root}/{path}")
        })
    }

    fn short_name<'a>(&self, name: &'a str) -> &'a str {
        name.strip_prefix(self.root().as_str())
            .and_then(|rest| rest.strip_prefix('/'))
            .unwrap_or(name)
    }
}

/// The path segments of `v1/{name}` with a `:method` on the last one.
fn resource(name: &str, method: &str) -> Vec<String> {
    let mut path: Vec<String> = std::iter::once("v1")
        .chain(name.split('/'))
        .map(str::to_string)
        .collect();
    if let Some(last) = path.last_mut() {
        last.push_str(method);
    }
    path
}

fn read_statement(statement: &str) -> Result<Operation, StoreError> {
    if let Some(operation) = parse_operation(statement) {
        return operation;
    }
    let mut body = Map::new();
    body.insert(
        "structuredQuery".into(),
        Value::Object(parse_object(skip_line_comments(statement))?),
    );
    Ok(Operation {
        name: "runQuery".into(),
        body,
    })
}

fn effect_of(operation: &Operation) -> Effect {
    match operation.name.as_str() {
        "runQuery" | "runAggregationQuery" | "get" => Effect::Read,
        _ => Effect::Write,
    }
}

/// Whether to run a query again without its cost report. Google documents no
/// extra permission for one, but if it is refused the query still has to run.
fn retry_without_cost(operation: &str, explain: bool, status: u16) -> bool {
    explain && status == 403 && matches!(operation, "runQuery" | "runAggregationQuery")
}

/// Whether Google wants to be told which project a person's own sign-in is
/// used for. A service account needs no such header, and may not send it.
fn wants_quota_project(reply: &Reply) -> bool {
    reply.status == 403 && reply.body.contains("quota project")
}

/// How to go on after a page of a query.
#[derive(Clone, Debug, PartialEq)]
struct Paging {
    /// Field paths in full sort order, ending with the document name.
    order: Vec<String>,
    page_size: usize,
    /// Documents the query's own limit still allows, this page included.
    left: Option<usize>,
}

#[derive(Debug, PartialEq)]
struct Request {
    call: Call,
    paging: Option<Paging>,
}

fn build(
    home: &Home,
    operation: Operation,
    page: Option<&str>,
    limit: usize,
    explain: bool,
) -> Result<Request, StoreError> {
    let mut operation = operation;
    let name = operation.name.clone();
    let request = match name.as_str() {
        "runQuery" | "runAggregationQuery" => {
            let parent =
                home.full_name(&operation.take_optional_text("parent")?.unwrap_or_default())?;
            let field = if name == "runQuery" {
                "structuredQuery"
            } else {
                "structuredAggregationQuery"
            };
            let Some(Value::Object(mut query)) = operation.body.remove(field) else {
                return Err(StoreError::Failed(format!(
                    "{name} needs \"{field}\" with a JSON object"
                )));
            };
            let paging = if name == "runQuery" {
                page_query(&mut query, page, limit)?
            } else {
                None
            };
            let mut body = Map::new();
            body.insert(field.into(), Value::Object(query));
            if let Some(time) = operation.take_optional_text("readTime")? {
                body.insert("readTime".into(), time.into());
            }
            // Runs the query as usual and adds how many documents it read.
            if explain {
                body.insert("explainOptions".into(), json!({"analyze": true}));
            }
            Request {
                call: Call::new(Method::POST, resource(&parent, &format!(":{name}")))
                    .json(&Value::Object(body)),
                paging,
            }
        }
        "get" => {
            let name = home.full_name(&operation.take_text("path")?)?;
            let below = home.short_name(&name);
            // An odd path is a collection, and reading that lists it.
            if below == name || !below.split('/').count().is_multiple_of(2) {
                return Err(StoreError::Failed(
                    "get needs the path of one document, such as users/alice".into(),
                ));
            }
            Request {
                call: Call::new(Method::GET, resource(&name, "")),
                paging: None,
            }
        }
        "commit" => {
            let Some(Value::Array(mut writes)) = operation.body.remove("writes") else {
                return Err(StoreError::Failed(
                    "commit needs \"writes\" with a list".into(),
                ));
            };
            for write in &mut writes {
                own_names(home, write)?;
            }
            Request {
                call: Call::new(Method::POST, resource(&home.root(), ":commit"))
                    .json(&json!({ "writes": writes })),
                paging: None,
            }
        }
        _ => {
            return Err(StoreError::NotAllowed(format!(
                "SQLly does not run the Firestore operation {name}"
            )));
        }
    };
    match operation.body.keys().next() {
        Some(field) => Err(StoreError::Failed(format!("{name} has no \"{field}\""))),
        None => Ok(request),
    }
}

/// Give a write its full document name, and refuse another database's.
fn own_names(home: &Home, write: &mut Value) -> Result<(), StoreError> {
    let slots = [
        write
            .pointer("/update/name")
            .is_some()
            .then_some("/update/name"),
        write.pointer("/delete").is_some().then_some("/delete"),
        write
            .pointer("/transform/document")
            .is_some()
            .then_some("/transform/document"),
    ];
    let mut named = false;
    for slot in slots.into_iter().flatten() {
        if let Some(name) = write.pointer_mut(slot) {
            let full = home.full_name(name.as_str().unwrap_or_default())?;
            if full == home.root() {
                break;
            }
            *name = Value::String(full);
            named = true;
        }
    }
    if named {
        Ok(())
    } else {
        Err(StoreError::Failed(
            "each write needs \"update\" with a \"name\", or \"delete\" with a document path"
                .into(),
        ))
    }
}

/// Bound a query to one page and put it in a full order, so that the last
/// document of a page can start the next one.
fn page_query(
    query: &mut Map<String, Value>,
    page: Option<&str>,
    limit: usize,
) -> Result<Option<Paging>, StoreError> {
    if query.get("limit").is_some_and(|own| own.as_u64().is_none()) {
        return Err(StoreError::Failed(
            "\"limit\" must be a whole number".into(),
        ));
    }
    let own_limit = query
        .get("limit")
        .and_then(Value::as_u64)
        .and_then(|own| usize::try_from(own).ok());
    // A nearest-neighbour search has its own order and limit, and no pages.
    if query.contains_key("findNearest") {
        return if page.is_none() {
            Ok(None)
        } else {
            Err(StoreError::Failed(
                "a nearest-neighbour search has only one page".into(),
            ))
        };
    }
    let mut left = own_limit;
    let order = full_order(query);
    if let Some(mut cursor) = read_cursor(page)? {
        let Some(Value::Array(values)) = cursor.remove("after") else {
            return Err(StoreError::Failed("the page cursor is not valid".into()));
        };
        left = cursor
            .get("left")
            .and_then(Value::as_u64)
            .and_then(|left| usize::try_from(left).ok());
        query.insert("startAt".into(), json!({"values": values, "before": false}));
        query.remove("offset");
    }
    let page_size = limit.clamp(1, MAX_PAGE);
    let asked = left.map_or(page_size, |left| left.min(page_size));
    if left.is_none_or(|left| left > asked)
        && let Some(field) = hidden_order_field(query, &order)
    {
        return Err(StoreError::Failed(format!(
            "add {field} to \"select\": the query is sorted by it, and the next page starts from its last value"
        )));
    }
    query.insert("limit".into(), asked.into());
    query.insert(
        "orderBy".into(),
        order
            .iter()
            .map(
                |(field, direction)| json!({"field": {"fieldPath": field}, "direction": direction}),
            )
            .collect(),
    );
    Ok(Some(Paging {
        order: order.into_iter().map(|(field, _)| field).collect(),
        page_size: asked,
        left,
    }))
}

/// The order Firestore itself completes a query with: the fields given, then
/// each other field with an inequality by name, then the document name, in the
/// direction of the last one given.
fn full_order(query: &Map<String, Value>) -> Vec<(String, String)> {
    let mut order: Vec<(String, String)> = query
        .get("orderBy")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let field = entry.pointer("/field/fieldPath")?.as_str()?;
            let direction = match entry.get("direction").and_then(Value::as_str) {
                Some("DESCENDING") => "DESCENDING",
                _ => "ASCENDING",
            };
            Some((field.to_string(), direction.to_string()))
        })
        .collect();
    let direction = order
        .last()
        .map_or_else(|| "ASCENDING".to_string(), |(_, last)| last.clone());
    let mut compared = BTreeSet::new();
    if let Some(filter) = query.get("where") {
        inequality_fields(filter, &mut compared);
    }
    compared.remove(NAME);
    for field in compared.into_iter().chain([NAME.to_string()]) {
        if !order.iter().any(|(have, _)| *have == field) {
            order.push((field, direction.clone()));
        }
    }
    order
}

fn inequality_fields(filter: &Value, found: &mut BTreeSet<String>) {
    if let Some(filters) = filter
        .pointer("/compositeFilter/filters")
        .and_then(Value::as_array)
    {
        for inner in filters {
            inequality_fields(inner, found);
        }
    }
    for (kind, equalities) in [
        (
            "fieldFilter",
            ["EQUAL", "IN", "ARRAY_CONTAINS", "ARRAY_CONTAINS_ANY"].as_slice(),
        ),
        ("unaryFilter", ["IS_NULL", "IS_NAN"].as_slice()),
    ] {
        let Some(test) = filter.get(kind) else {
            continue;
        };
        let op = test.get("op").and_then(Value::as_str).unwrap_or_default();
        if !equalities.contains(&op)
            && let Some(field) = test.pointer("/field/fieldPath").and_then(Value::as_str)
        {
            found.insert(field.to_string());
        }
    }
}

/// A sort field the query's `select` leaves out of the reply.
fn hidden_order_field(query: &Map<String, Value>, order: &[(String, String)]) -> Option<String> {
    let shown: Vec<&str> = query
        .get("select")?
        .get("fields")?
        .as_array()?
        .iter()
        .filter_map(|field| field.get("fieldPath")?.as_str())
        .collect();
    if shown.is_empty() {
        return None;
    }
    order
        .iter()
        .map(|(field, _)| field)
        .find(|field| {
            *field != NAME
                && !shown.iter().any(|shown| {
                    field
                        .strip_prefix(shown)
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                })
        })
        .cloned()
}

/// The parts of a field path; `` `a.b` `` is one part.
fn path_parts(path: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut quoted = false;
    let mut chars = path.chars();
    while let Some(c) = chars.next() {
        match c {
            '`' => quoted = !quoted,
            '.' if !quoted => parts.push(String::new()),
            '\\' if quoted => {
                if let (Some(part), Some(next)) = (parts.last_mut(), chars.next()) {
                    part.push(next);
                }
            }
            c => {
                if let Some(part) = parts.last_mut() {
                    part.push(c);
                }
            }
        }
    }
    parts
}

/// The typed value a document has at a sort field.
fn sort_value(document: &Value, path: &str) -> Option<Value> {
    if path == NAME {
        return Some(json!({"referenceValue": document.get("name")?}));
    }
    let mut fields = document.get("fields")?;
    let parts = path_parts(path);
    let (last, parents) = parts.split_last()?;
    for part in parents {
        fields = fields.get(part)?.pointer("/mapValue/fields")?;
    }
    fields.get(last).cloned()
}

/// A typed Firestore value as plain JSON. Times, references, places and bytes
/// keep their Firestore type name, since JSON has none of them.
fn plain(value: &Value) -> Value {
    let Some((kind, inner)) = value.as_object().and_then(|object| object.iter().next()) else {
        return value.clone();
    };
    match (kind.as_str(), inner) {
        ("nullValue", _) => Value::Null,
        ("booleanValue" | "stringValue" | "doubleValue", inner) => inner.clone(),
        ("integerValue", Value::String(digits)) => number_value(digits),
        ("integerValue", inner) => inner.clone(),
        ("arrayValue", inner) => inner
            .get("values")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(plain)
            .collect(),
        ("mapValue", inner) => Value::Object(plain_fields(inner.get("fields"))),
        _ => value.clone(),
    }
}

fn plain_fields(fields: Option<&Value>) -> Map<String, Value> {
    fields
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(name, value)| (name.clone(), plain(value)))
        .collect()
}

/// A document with its path below the database under `__name__`.
fn plain_document(home: &Home, document: &Value) -> Value {
    let mut out = Map::new();
    if let Some(name) = document.get("name").and_then(Value::as_str) {
        out.insert(NAME.into(), home.short_name(name).into());
    }
    out.extend(plain_fields(document.get("fields")));
    Value::Object(out)
}

fn read_reply(home: &Home, paging: Option<&Paging>, reply: &Reply) -> Result<Page, StoreError> {
    if !reply.ok() {
        return Err(service_error(reply));
    }
    let body = reply.json()?;
    // Queries answer with a list; other calls with one object.
    let Value::Array(parts) = &body else {
        let documents = if body.get("name").is_some() {
            vec![plain_document(home, &body)]
        } else {
            vec![body.clone()]
        };
        return Ok(Page {
            documents,
            ..Page::default()
        });
    };
    if let Some(error) = parts.iter().find_map(|part| part.get("error")) {
        return Err(error_from(reply.status, error));
    }
    let found: Vec<&Value> = parts
        .iter()
        .filter_map(|part| part.get("document"))
        .collect();
    let mut documents: Vec<Value> = found
        .iter()
        .map(|document| plain_document(home, document))
        .collect();
    documents.extend(
        parts
            .iter()
            .filter_map(|part| part.pointer("/result/aggregateFields"))
            .map(|fields| Value::Object(plain_fields(Some(fields)))),
    );
    let cost = parts
        .iter()
        .filter_map(|part| {
            let reads = part.pointer("/explainMetrics/executionStats/readOperations")?;
            reads
                .as_f64()
                .or_else(|| reads.as_str().and_then(|text| text.parse().ok()))
        })
        .next_back()
        .map(|reads| (reads, COST_UNIT.to_string()));
    Ok(Page {
        next: next_cursor(paging, &found)?,
        documents,
        cost,
    })
}

fn next_cursor(paging: Option<&Paging>, found: &[&Value]) -> Result<Option<String>, StoreError> {
    let (Some(paging), Some(last)) = (paging, found.last()) else {
        return Ok(None);
    };
    let left = paging.left.map(|left| left.saturating_sub(found.len()));
    if found.len() < paging.page_size || left == Some(0) {
        return Ok(None);
    }
    let after = paging
        .order
        .iter()
        .map(|field| sort_value(last, field))
        .collect::<Option<Vec<Value>>>()
        .ok_or_else(|| {
            StoreError::Failed(
                "the last document has no value for a field the query sorts by, so the next page cannot be found"
                    .into(),
            )
        })?;
    Ok(Some(json!({"after": after, "left": left}).to_string()))
}

fn service_error(reply: &Reply) -> StoreError {
    let parsed = parse_json(&reply.body).unwrap_or_default();
    // A query's error comes inside the list its results would be in.
    match parsed.get("error").or_else(|| parsed.get(0)?.get("error")) {
        Some(error) => error_from(reply.status, error),
        None => status_error(reply.status, plain_message(reply.status, &reply.body)),
    }
}

fn error_from(status: u16, error: &Value) -> StoreError {
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Firestore refused the request")
        .to_string();
    match error.get("status").and_then(Value::as_str) {
        Some("UNAUTHENTICATED") => StoreError::SignIn(message),
        Some("NOT_FOUND") => StoreError::NotFound(message),
        Some("RESOURCE_EXHAUSTED") => StoreError::Throttled(message),
        // The service ended these without saying what became of a commit.
        Some("CANCELLED" | "DEADLINE_EXCEEDED" | "INTERNAL" | "UNAVAILABLE" | "UNKNOWN") => {
            StoreError::Unclear(message)
        }
        Some(_) => StoreError::Failed(message),
        None => status_error(status, message),
    }
}

struct Firestore {
    http: Http,
    emulator: bool,
    home: Home,
    /// The connection's database field, which callers may pass back.
    named: String,
}

impl Firestore {
    async fn send(&self, call: Call) -> Result<Reply, StoreError> {
        let token = if self.emulator {
            // The emulator's own word for its administrator.
            "owner".to_string()
        } else {
            cloud::sign_in()?.google_token(SCOPE).await?
        };
        let call = call.header("authorization", format!("Bearer {token}"));
        let reply = self.http.send(call.clone()).await?;
        if self.emulator || !wants_quota_project(&reply) {
            return Ok(reply);
        }
        let project = self.home.project.as_str();
        self.http
            .send(call.header("x-goog-user-project", project))
            .await
    }

    /// The collections below the database, or below one document.
    async fn collections(&self, home: &Home, below: &str) -> Result<Vec<Container>, StoreError> {
        let parent = home.full_name(below)?;
        let shown_parent = if below.is_empty() {
            home.database.clone()
        } else {
            below.to_string()
        };
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        let mut token = String::new();
        loop {
            let reply = self
                .send(
                    Call::new(Method::POST, resource(&parent, ":listCollectionIds"))
                        .json(&json!({"pageSize": 300, "pageToken": token})),
                )
                .await?;
            if !reply.ok() {
                return Err(service_error(&reply));
            }
            let body = reply.json()?;
            for id in body
                .get("collectionIds")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                found.push(Container {
                    name: id.to_string(),
                    parent: Some(shown_parent.clone()),
                    kind: "collection".into(),
                });
            }
            match body.get("nextPageToken").and_then(Value::as_str) {
                Some(next) if !next.is_empty() && seen.insert(next.to_string()) => {
                    token = next.to_string();
                }
                _ => return Ok(found),
            }
        }
    }
}

#[async_trait]
impl DocStore for Firestore {
    /// The connection's database; its collections; or, for a document path
    /// such as `users/alice`, the collections below that document.
    async fn containers(
        &self,
        parent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Container>, StoreError> {
        let Some(parent) = parent else {
            return Ok(vec![Container {
                name: self.home.database.clone(),
                parent: None,
                kind: "database".into(),
            }]);
        };
        if parent.contains('/') && parent.trim() != self.named {
            return until_cancelled(cancel, self.collections(&self.home, parent)).await;
        }
        let home = self.home.choose(&self.named, Some(parent))?;
        until_cancelled(cancel, self.collections(&home, "")).await
    }

    fn effect(&self, statement: &str) -> Effect {
        read_statement(statement).map_or(Effect::Write, |operation| effect_of(&operation))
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
        let operation = read_statement(statement)?;
        gate(effect_of(&operation), allow_writes)?;
        let home = self.home.choose(&self.named, database)?;
        until_cancelled(cancel, async {
            let explain = !self.emulator;
            let first = build(&home, operation.clone(), page, limit, explain)?;
            let mut paging = first.paging;
            let mut reply = self.send(first.call).await?;
            if retry_without_cost(&operation.name, explain, reply.status) {
                let plain = build(&home, operation.clone(), page, limit, false)?;
                paging = plain.paging;
                reply = self.send(plain.call).await?;
            }
            read_reply(&home, paging.as_ref(), &reply)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::test_profile;
    use reqwest::header::HeaderMap;

    fn home() -> Home {
        Home::of("demo-shop").unwrap()
    }

    fn request(statement: &str, page: Option<&str>, limit: usize) -> Result<Request, StoreError> {
        build(&home(), read_statement(statement)?, page, limit, true)
    }

    fn query_of(request: &Request) -> Value {
        parse_json(request.call.body.as_deref().unwrap()).unwrap()["structuredQuery"].clone()
    }

    fn reply(status: u16, body: Value) -> Reply {
        Reply {
            status,
            headers: HeaderMap::new(),
            body: body.to_string(),
        }
    }

    fn found(id: &str, age: &str) -> Value {
        json!({"document": {
            "name": format!("projects/demo-shop/databases/(default)/documents/users/{id}"),
            "fields": {"age": {"integerValue": age}},
            "createTime": "2026-01-01T00:00:00Z"
        }, "readTime": "2026-01-01T00:00:00Z"})
    }

    #[test]
    fn a_token_goes_only_to_google() {
        assert_eq!(
            target(&test_profile("", "")).unwrap(),
            (Origin::cloud(HOST), false)
        );
        let http = target(&test_profile("http://firestore.googleapis.com", "")).unwrap();
        assert_eq!(http, (Origin::cloud(HOST), false));
        let (origin, emulator) = target(&test_profile("http://127.0.0.1:8080", "")).unwrap();
        assert!(emulator && !origin.https);
        for stranger in ["firestore.googleapis.com.evil.com", "evil.googleapis.com"] {
            assert!(matches!(
                target(&test_profile(stranger, "")),
                Err(StoreError::NotAllowed(_))
            ));
        }
    }

    #[test]
    fn names_stay_in_the_connections_database() {
        let root = "projects/demo-shop/databases/(default)/documents";
        assert_eq!(
            home().full_name("users/a").unwrap(),
            format!("{root}/users/a")
        );
        assert_eq!(
            home().full_name(&format!("{root}/users")).unwrap(),
            format!("{root}/users")
        );
        assert!(
            home()
                .full_name("projects/other/databases/(default)/documents/x")
                .is_err()
        );
        assert!(Home::of("").is_err());
        assert!(Home::of("shop/../x").is_err());
        assert_eq!(Home::of("shop/eu").unwrap().database, "eu");
    }

    /// Callers pass the connection's database field for the database.
    #[test]
    fn the_connections_own_database_text_means_its_home() {
        for text in ["demo-shop", "demo-shop/eu"] {
            let home = Home::of(text).unwrap();
            assert_eq!(home.choose(text, Some(text)).unwrap(), home);
            assert_eq!(home.choose(text, None).unwrap(), home);
            assert_eq!(home.choose(text, Some("us")).unwrap().database, "us");
        }
        assert!(home().choose("demo-shop", Some("a/b")).is_err());
    }

    #[test]
    fn a_denied_cost_report_does_not_fail_the_query() {
        assert!(retry_without_cost("runQuery", true, 403));
        assert!(retry_without_cost("runAggregationQuery", true, 403));
        for (operation, explain, status) in [
            ("runQuery", false, 403),
            ("runQuery", true, 400),
            ("commit", true, 403),
        ] {
            assert!(!retry_without_cost(operation, explain, status));
        }
        let body = |explain: bool| {
            let operation = read_statement("{\"from\":[]}").unwrap();
            let made = build(&home(), operation, None, 5, explain).unwrap();
            parse_json(&made.call.body.unwrap()).unwrap()
        };
        assert_eq!(body(true)["explainOptions"], json!({"analyze": true}));
        assert!(body(false).get("explainOptions").is_none());
        assert_eq!(
            body(true)["structuredQuery"],
            body(false)["structuredQuery"]
        );
    }

    #[test]
    fn a_missing_quota_project_is_told_from_a_refusal() {
        let refused = |message: &str| {
            wants_quota_project(&reply(
                403,
                json!([{"error": {"code": 403, "message": message, "status": "PERMISSION_DENIED"}}]),
            ))
        };
        assert!(refused(
            "The firestore.googleapis.com API requires a quota project, which is not set by default."
        ));
        assert!(!refused("Missing or insufficient permissions."));
    }

    #[test]
    fn a_query_is_bounded_and_fully_ordered() {
        let made = request(
            r#"{"from":[{"collectionId":"users"}],"where":{"compositeFilter":{"op":"AND","filters":[
                {"fieldFilter":{"field":{"fieldPath":"city"},"op":"EQUAL","value":{"stringValue":"x"}}},
                {"fieldFilter":{"field":{"fieldPath":"z"},"op":"NOT_EQUAL","value":{"integerValue":"1"}}},
                {"fieldFilter":{"field":{"fieldPath":"b"},"op":"GREATER_THAN","value":{"integerValue":"1"}}}]}},
                "orderBy":[{"field":{"fieldPath":"age"},"direction":"DESCENDING"}]}"#,
            None,
            50,
        )
        .unwrap();
        let url = made.call.url(&Origin::cloud(HOST)).unwrap();
        assert_eq!(
            url.as_str(),
            "https://firestore.googleapis.com/v1/projects/demo-shop/databases/(default)/documents:runQuery"
        );
        assert_eq!(query_of(&made)["limit"], 50);
        assert_eq!(made.paging.unwrap().order, ["age", "b", "z", "__name__"]);
        let query = query_of(&request("{\"from\":[]}", None, 5).unwrap());
        assert_eq!(query["orderBy"][0]["direction"], "ASCENDING");
    }

    #[test]
    fn pages_follow_the_last_document_and_keep_the_querys_limit() {
        let statement = r#"{"from":[{"collectionId":"users"}],"offset":3,"limit":5,"orderBy":[{"field":{"fieldPath":"age"}}]}"#;
        let first = request(statement, None, 2).unwrap();
        assert_eq!(query_of(&first)["limit"], 2);
        let body = json!([
            found("a", "1"),
            found("b", "9007199254740993"),
            {"explainMetrics": {"executionStats": {"readOperations": "2"}}}
        ]);
        let page = read_reply(&home(), first.paging.as_ref(), &reply(200, body)).unwrap();
        assert_eq!(
            page.documents[1],
            json!({"__name__": "users/b", "age": 9007199254740993_i64})
        );
        assert_eq!(page.cost, Some((2.0, "document reads".into())));

        let second = request(statement, page.next.as_deref(), 50).unwrap();
        let query = query_of(&second);
        assert_eq!(query["limit"], 3);
        assert!(query.get("offset").is_none());
        assert_eq!(query["startAt"]["before"], false);
        assert_eq!(
            query["startAt"]["values"],
            json!([
                {"integerValue": "9007199254740993"},
                {"referenceValue": "projects/demo-shop/databases/(default)/documents/users/b"}
            ])
        );
        let body = json!([found("c", "3"), found("d", "4"), found("e", "5")]);
        let page = read_reply(&home(), second.paging.as_ref(), &reply(200, body)).unwrap();
        assert_eq!(page.next, None);
    }

    #[test]
    fn a_projection_must_carry_its_sort_field() {
        let statement = r#"{"from":[{"collectionId":"u"}],"select":{"fields":[{"fieldPath":"name"}]},"orderBy":[{"field":{"fieldPath":"age"}}]}"#;
        assert!(request(statement, None, 5).is_err());
        let small = statement.replacen('{', "{\"limit\":3,", 1);
        assert!(request(&small, None, 5).is_ok());
        // Not a number, so it would not have limited anything.
        let text = statement.replacen('{', "{\"limit\":\"3\",", 1);
        assert!(request(&text, None, 5).is_err());
    }

    #[test]
    fn nested_and_quoted_sort_fields_are_found() {
        let document = json!({"name": "n", "fields": {
            "a": {"mapValue": {"fields": {"b.c": {"stringValue": "x"}}}}
        }});
        assert_eq!(
            sort_value(&document, "a.`b.c`"),
            Some(json!({"stringValue": "x"}))
        );
        assert_eq!(sort_value(&document, "a.b"), None);
    }

    #[test]
    fn anything_not_proven_to_read_is_a_write() {
        let effect = |text: &str| {
            read_statement(text).map_or(Effect::Write, |operation| effect_of(&operation))
        };
        assert_eq!(effect("{\"from\":[]}"), Effect::Read);
        assert_eq!(effect("// all\n{\"from\":[]}"), Effect::Read);
        assert_eq!(effect("get {\"path\":\"a/b\"}"), Effect::Read);
        for write in [
            "commit {\"writes\":[]}",
            "batchWrite {}",
            "runquery {}",
            "",
            "{",
            "[]",
        ] {
            assert_eq!(effect(write), Effect::Write, "{write}");
        }
        assert!(matches!(
            request("batchWrite {}", None, 1),
            Err(StoreError::NotAllowed(_))
        ));
        assert!(
            request(
                "runQuery {\"structuredQuery\":{},\"newTransaction\":{}}",
                None,
                1
            )
            .is_err()
        );
    }

    #[test]
    fn get_reads_one_document_only() {
        assert!(request("get {\"path\":\"users/a\"}", None, 1).is_ok());
        for bad in ["users", "", "users/a/orders"] {
            let statement = format!("get {}", json!({ "path": bad }));
            assert!(request(&statement, None, 1).is_err(), "{bad}");
        }
    }

    #[test]
    fn writes_get_full_names() {
        let made = request("commit {\"writes\":[{\"delete\":\"users/a\"}]}", None, 1).unwrap();
        assert!(
            made.call
                .body
                .unwrap()
                .contains("projects/demo-shop/databases/(default)/documents/users/a")
        );
        for bad in [
            "commit {\"writes\":[{\"delete\":\"projects/other/databases/(default)/documents/users/a\"}]}",
            "commit {\"writes\":[{\"update\":{\"fields\":{}}}]}",
            "commit {\"writes\":[{\"delete\":\"\"}]}",
        ] {
            assert!(request(bad, None, 1).is_err(), "{bad}");
        }
    }

    #[test]
    fn values_without_a_json_type_keep_their_name() {
        let value = json!({"mapValue": {"fields": {
            "at": {"timestampValue": "2026-01-01T00:00:00Z"},
            "none": {"nullValue": null},
            "list": {"arrayValue": {"values": [{"doubleValue": 1.5}, {"booleanValue": true}]}},
            "empty": {"arrayValue": {}}
        }}});
        assert_eq!(
            plain(&value),
            json!({
                "at": {"timestampValue": "2026-01-01T00:00:00Z"},
                "none": null, "list": [1.5, true], "empty": []
            })
        );
    }

    #[test]
    fn errors_keep_their_meaning_inside_a_list() {
        let body = json!([{"error": {"code": 429, "message": "Quota exceeded.", "status": "RESOURCE_EXHAUSTED"}}]);
        assert!(matches!(
            service_error(&reply(429, body)),
            StoreError::Throttled(_)
        ));
        let body = json!({"error": {"code": 401, "message": "m", "status": "UNAUTHENTICATED"}});
        assert!(matches!(
            service_error(&reply(401, body)),
            StoreError::SignIn(_)
        ));
        let body = json!({"error": {"code": 503, "message": "m", "status": "UNAVAILABLE"}});
        assert!(matches!(
            service_error(&reply(503, body)),
            StoreError::Unclear(_)
        ));
        let body = json!({"error": {"code": 409, "message": "m", "status": "ABORTED"}});
        assert!(matches!(
            service_error(&reply(409, body)),
            StoreError::Failed(_)
        ));
    }
}
