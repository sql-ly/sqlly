//! Qdrant over its REST API, in the cloud or self-hosted.
//!
//! A statement is an operation with its JSON request plus the collection:
//! `query {"collection": "docs", "query": [0.1, 0.2], "limit": 5}`.

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{Map, Value, json};
use sqlly_core::ConnectionProfile;
use tokio_util::sync::CancellationToken;

use super::{SearchBy, VectorSearch, vector_json};
use crate::shared::{
    Call, Http, Operation, Origin, Reply, Secret, gate, is_local_host, parse_json, parse_operation,
    plain_message, read_cursor, secret, status_error, until_cancelled,
};
use crate::{Container, DocStore, Effect, Page, StoreError};

const PORT: u16 = 6333;
const CLOUD: &str = ".cloud.qdrant.io";
const COST_UNIT: &str = "CPU units";
const MAX_PAGE: usize = 1000;
const READS: [&str; 5] = ["collection", "count", "points", "query", "scroll"];

/// Open the store behind `profile`. Nothing is sent yet.
///
/// Qdrant is usually self-hosted, so any host the user names is the user's
/// own; the key still needs verified TLS or a local host.
pub fn open(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<Box<dyn DocStore>, StoreError> {
    let mut origin = Origin::of(profile, PORT)?;
    if origin.host.ends_with(CLOUD) {
        origin.https = true;
    }
    let key = secret(password);
    let needs_care = key.is_some() && !is_local_host(&origin.host);
    Ok(Box::new(Qdrant {
        http: Http::new(profile, origin, needs_care)?,
        key,
    }))
}

/// The statement that reads the first page of a collection.
pub fn browse_statement(_parent: Option<&str>, name: &str) -> String {
    format!("scroll {}", json!({ "collection": name }))
}

/// The statement for a filled-in search form.
pub fn search_statement(search: &VectorSearch) -> String {
    let query = match &search.by {
        SearchBy::Vector(vector) => vector_json(vector),
        SearchBy::Record(id) => point_id(id),
    };
    let mut body = json!({
        "collection": search.container,
        "query": query,
        "limit": search.limit,
    });
    if let Some(filter) = &search.filter {
        body["filter"] = filter.clone();
    }
    format!("query {body}")
}

/// Point ids are unsigned numbers or UUIDs.
fn point_id(text: &str) -> Value {
    match text.trim().parse::<u64>() {
        Ok(number) => number.into(),
        Err(_) => text.trim().into(),
    }
}

fn read_statement(statement: &str) -> Result<Operation, StoreError> {
    parse_operation(statement).unwrap_or_else(|| {
        Err(StoreError::Failed(
            "write a Qdrant request as an operation and its JSON, such as scroll {\"collection\": \"docs\"}"
                .into(),
        ))
    })
}

fn effect_of(operation: &Operation) -> Effect {
    if READS.contains(&operation.name.as_str()) {
        Effect::Read
    } else {
        Effect::Write
    }
}

#[derive(Debug, PartialEq)]
struct Request {
    operation: String,
    call: Call,
    /// Set for `query`, which pages by position.
    paging: Option<Position>,
}

/// Where a page of `query` starts and how many points it asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Position {
    offset: u64,
    page_size: usize,
    /// Points the statement's own limit still allows, this page included.
    left: Option<u64>,
}

fn build(
    mut operation: Operation,
    page: Option<&str>,
    limit: usize,
) -> Result<Request, StoreError> {
    let collection = operation.take_text("collection")?;
    let name = operation.name;
    let mut body = operation.body;
    let page_size = limit.clamp(1, MAX_PAGE);
    let cursor = read_cursor(page)?;
    let points = |rest: &[&str]| {
        let mut path = vec![
            "collections".to_string(),
            collection.clone(),
            "points".into(),
        ];
        path.extend(rest.iter().map(|part| (*part).to_string()));
        path
    };
    let mut paging = None;
    let (method, path) = match name.as_str() {
        "query" => {
            let position = position(&body, cursor.as_ref(), page_size)?;
            // Every random sample is drawn anew, so a second page would
            // repeat points. It is one page, of the size asked for.
            let random = body.get("query").is_some_and(|q| q.get("sample").is_some());
            let size = match position.left {
                Some(own) if random => own,
                _ => position.page_size as u64,
            };
            body.insert("offset".into(), position.offset.into());
            body.insert("limit".into(), size.into());
            body.entry("with_payload").or_insert(Value::Bool(true));
            paging = (!random).then_some(position);
            (Method::POST, points(&["query"]))
        }
        "scroll" => {
            if body.contains_key("order_by") {
                return Err(StoreError::NotAllowed(
                    "a sorted scroll has no next page; use query {\"query\": {\"order_by\": \"field\"}} instead"
                        .into(),
                ));
            }
            let own = body.get("limit").and_then(Value::as_u64);
            let size = own.map_or(page_size as u64, |own| own.min(page_size as u64));
            body.insert("limit".into(), size.into());
            if let Some(mut cursor) = cursor {
                let offset = cursor
                    .remove("offset")
                    .ok_or_else(|| StoreError::Failed("the page cursor is not valid".into()))?;
                body.insert("offset".into(), offset);
            }
            (Method::POST, points(&["scroll"]))
        }
        "count" => (Method::POST, points(&["count"])),
        "points" => {
            body.entry("with_payload").or_insert(Value::Bool(true));
            (Method::POST, points(&[]))
        }
        "collection" => (
            Method::GET,
            vec!["collections".to_string(), collection.clone()],
        ),
        "upsert" => (Method::PUT, points(&[])),
        "delete" => (Method::POST, points(&["delete"])),
        "setPayload" => (Method::POST, points(&["payload"])),
        _ => {
            return Err(StoreError::NotAllowed(format!(
                "SQLly does not run the Qdrant operation {name}"
            )));
        }
    };
    let mut call = Call::new(method, path);
    if call.method != Method::GET {
        call = call.json(&Value::Object(body));
    }
    if !READS.contains(&name.as_str()) {
        // Answer when the change is applied, not when it is queued.
        call = call.query("wait", "true");
    }
    Ok(Request {
        operation: name,
        call,
        paging,
    })
}

fn position(
    body: &Map<String, Value>,
    cursor: Option<&Map<String, Value>>,
    page_size: usize,
) -> Result<Position, StoreError> {
    let source = cursor.unwrap_or(body);
    let number = |name: &str| source.get(name).and_then(Value::as_u64);
    let left = number(if cursor.is_some() { "left" } else { "limit" });
    let offset = match (number("offset"), cursor) {
        (Some(offset), _) => offset,
        (None, None) => 0,
        (None, Some(_)) => {
            return Err(StoreError::Failed("the page cursor is not valid".into()));
        }
    };
    Ok(Position {
        offset,
        page_size: left
            .and_then(|left| usize::try_from(left).ok())
            .map_or(page_size, |left| left.min(page_size)),
        left,
    })
}

fn read_reply(request: &Request, reply: &Reply) -> Result<Page, StoreError> {
    if !reply.ok() {
        return Err(service_error(reply));
    }
    let body = reply.json()?;
    let result = body.get("result").cloned().unwrap_or_default();
    let list = |value: Option<&Value>| value.and_then(Value::as_array).cloned().unwrap_or_default();
    let (documents, next) = match request.operation.as_str() {
        "query" => {
            let found = list(result.get("points"));
            let next = request.paging.and_then(|at| next_position(at, found.len()));
            (found, next)
        }
        "scroll" => {
            let next = result
                .get("next_page_offset")
                .filter(|offset| !offset.is_null())
                .map(|offset| json!({ "offset": offset }).to_string());
            (list(result.get("points")), next)
        }
        "points" => (list(Some(&result)), None),
        _ => (vec![result], None),
    };
    let cost = body
        .pointer("/usage/hardware/cpu")
        .and_then(Value::as_f64)
        .map(|units| (units, COST_UNIT.to_string()));
    Ok(Page {
        documents,
        next,
        cost,
    })
}

fn next_position(at: Position, found: usize) -> Option<String> {
    let left = at.left.map(|left| left.saturating_sub(found as u64));
    let more = found >= at.page_size && at.page_size > 0 && left != Some(0);
    more.then(|| json!({"offset": at.offset + found as u64, "left": left}).to_string())
}

fn service_error(reply: &Reply) -> StoreError {
    let message = parse_json(&reply.body)
        .ok()
        .and_then(|body| Some(body.pointer("/status/error")?.as_str()?.to_string()))
        .unwrap_or_else(|| plain_message(reply.status, &reply.body));
    match reply.status {
        // Qdrant answers a missing or wrong key with either.
        401 | 403 => StoreError::SignIn(message),
        status => status_error(status, message),
    }
}

struct Qdrant {
    http: Http,
    key: Option<Secret>,
}

impl Qdrant {
    async fn send(&self, mut call: Call) -> Result<Reply, StoreError> {
        if let Some(key) = &self.key {
            call = call.header("api-key", key.reveal());
        }
        self.http.send(call).await
    }
}

#[async_trait]
impl DocStore for Qdrant {
    /// Collections have no parent and nothing inside them.
    async fn containers(
        &self,
        parent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Container>, StoreError> {
        if parent.is_some() {
            return Ok(Vec::new());
        }
        until_cancelled(cancel, async {
            let reply = self.send(Call::new(Method::GET, ["collections"])).await?;
            if !reply.ok() {
                return Err(service_error(&reply));
            }
            Ok(reply
                .json()?
                .pointer("/result/collections")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|collection| collection.get("name")?.as_str())
                .map(|name| Container {
                    name: name.to_string(),
                    parent: None,
                    kind: "collection".into(),
                })
                .collect())
        })
        .await
    }

    fn effect(&self, statement: &str) -> Effect {
        read_statement(statement).map_or(Effect::Write, |operation| effect_of(&operation))
    }

    /// Qdrant has no databases, so `_database` changes nothing.
    async fn run(
        &self,
        _database: Option<&str>,
        statement: &str,
        page: Option<&str>,
        limit: usize,
        allow_writes: bool,
        cancel: &CancellationToken,
    ) -> Result<Page, StoreError> {
        let operation = read_statement(statement)?;
        gate(effect_of(&operation), allow_writes)?;
        let request = build(operation, page, limit)?;
        let call = request.call.clone();
        until_cancelled(cancel, async {
            read_reply(&request, &self.send(call).await?)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::test_profile;
    use reqwest::header::HeaderMap;

    fn request(statement: &str, page: Option<&str>, limit: usize) -> Result<Request, StoreError> {
        build(read_statement(statement)?, page, limit)
    }

    fn body(request: &Request) -> Value {
        parse_json(request.call.body.as_deref().unwrap()).unwrap()
    }

    fn reply(status: u16, body: Value) -> Reply {
        Reply {
            status,
            headers: HeaderMap::new(),
            body: body.to_string(),
        }
    }

    #[test]
    fn a_key_is_never_sent_in_the_clear_to_a_remote_host() {
        let open_with = |server: &str, key: Option<&str>| open(&test_profile(server, ""), key);
        assert!(open_with("http://qdrant.example.com", Some("k")).is_err());
        assert!(open_with("http://qdrant.example.com", None).is_ok());
        assert!(open_with("http://localhost:6333", Some("k")).is_ok());
        assert!(open_with("https://x.us-east.aws.cloud.qdrant.io:6333", Some("k")).is_ok());
    }

    #[test]
    fn a_form_becomes_an_editable_search() {
        let mut search = VectorSearch {
            container: "docs".into(),
            namespace: None,
            by: SearchBy::Vector(vec![0.1, 0.25]),
            filter: Some(json!({"must": [{"key": "city", "match": {"value": "London"}}]})),
            limit: 3,
        };
        let made = request(&search_statement(&search), None, 50).unwrap();
        assert_eq!(made.call.path, ["collections", "docs", "points", "query"]);
        assert_eq!(body(&made)["query"], json!([0.1, 0.25]));
        assert_eq!(body(&made)["filter"]["must"][0]["key"], "city");
        assert_eq!(body(&made)["limit"], 3);
        assert!(body(&made).get("collection").is_none());
        search.by = SearchBy::Record("42".into());
        assert_eq!(
            body(&request(&search_statement(&search), None, 5).unwrap())["query"],
            42
        );
        search.by = SearchBy::Record("5c56c793-69f3-4fbf-87e6-c4bf54c28c26".into());
        assert!(body(&request(&search_statement(&search), None, 5).unwrap())["query"].is_string());
    }

    /// The reply in the "Query points" reference.
    #[test]
    fn a_search_pages_by_position_up_to_its_own_limit() {
        let statement = "query {\"collection\":\"docs\",\"query\":[1],\"limit\":5}";
        let first = request(statement, None, 2).unwrap();
        let point = json!({"id": 42, "version": 3, "score": 0.75, "payload": {"city": "London"}});
        let answer = reply(
            200,
            json!({"usage": {"hardware": {"cpu": 1}}, "time": 0.002, "status": "ok",
                "result": {"points": [point, point]}}),
        );
        let page = read_reply(&first, &answer).unwrap();
        assert_eq!(page.documents[0]["payload"]["city"], "London");
        assert_eq!(page.cost, Some((1.0, "CPU units".into())));
        let second = request(statement, page.next.as_deref(), 50).unwrap();
        assert_eq!(body(&second)["offset"], 2);
        assert_eq!(body(&second)["limit"], 3);
        let answer = reply(200, json!({"result": {"points": [point, point, point]}}));
        assert_eq!(read_reply(&second, &answer).unwrap().next, None);
    }

    #[test]
    fn a_random_sample_has_one_page() {
        let statement = "query {\"collection\":\"docs\",\"query\":{\"sample\":\"random\"}}";
        let made = request(statement, None, 2).unwrap();
        assert_eq!(body(&made)["limit"], 2);
        let answer = reply(200, json!({"result": {"points": [{"id": 1}, {"id": 2}]}}));
        assert_eq!(read_reply(&made, &answer).unwrap().next, None);
        let sized = statement.replacen('{', "{\"limit\":7,", 1);
        assert_eq!(body(&request(&sized, None, 2).unwrap())["limit"], 7);
    }

    #[test]
    fn a_scroll_uses_the_services_offset() {
        let statement = browse_statement(None, "docs");
        let first = request(&statement, None, 2).unwrap();
        assert_eq!(body(&first), json!({"limit": 2}));
        let answer = reply(
            200,
            json!({"result": {"points": [{"id": 1}], "next_page_offset": 18446744073709551615_u64}}),
        );
        let page = read_reply(&first, &answer).unwrap();
        let second = request(&statement, page.next.as_deref(), 2).unwrap();
        assert_eq!(body(&second)["offset"], u64::MAX);
        assert!(request("scroll {\"collection\":\"a\",\"order_by\":\"x\"}", None, 2).is_err());
    }

    #[test]
    fn anything_not_proven_to_read_is_a_write() {
        let effect = |text: &str| {
            read_statement(text).map_or(Effect::Write, |operation| effect_of(&operation))
        };
        assert_eq!(effect("count {\"collection\":\"a\"}"), Effect::Read);
        for write in [
            "delete {}",
            "upsert {}",
            "dropCollection {}",
            "Query {}",
            "{}",
            "",
        ] {
            assert_eq!(effect(write), Effect::Write, "{write}");
        }
        let upsert = request("upsert {\"collection\":\"a\",\"points\":[]}", None, 1).unwrap();
        assert_eq!(upsert.call.method, Method::PUT);
        assert_eq!(
            upsert.call.query,
            [("wait".to_string(), "true".to_string())]
        );
        assert!(matches!(
            request("dropCollection {\"collection\":\"a\"}", None, 1),
            Err(StoreError::NotAllowed(_))
        ));
    }

    #[test]
    fn errors_say_what_the_service_said() {
        let error = service_error(&reply(400, json!({"status": {"error": "Wrong input"}})));
        assert_eq!(error, StoreError::Failed("Wrong input".into()));
        assert!(matches!(
            service_error(&reply(403, json!(null))),
            StoreError::SignIn(_)
        ));
    }
}
