//! Pinecone over its REST API, and the local mock of it.
//!
//! A statement is an operation with its JSON request plus the index:
//! `query {"index": "docs", "id": "rec-1", "topK": 5}`. `records` lists one
//! page of ids and fetches those records.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{Map, Value, json};
use sqlly_core::ConnectionProfile;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::{SearchBy, VectorSearch, vector_json};
use crate::shared::{
    Call, Http, Operation, Origin, Reply, Secret, gate, is_local_host, parse_json, parse_operation,
    plain_message, secret, status_error, until_cancelled,
};
use crate::{Container, DocStore, Effect, Page, StoreError};

const HOST: &str = "api.pinecone.io";
const API_VERSION: &str = "2026-10";
const LOCAL_PORT: u16 = 5080;
const COST_UNIT: &str = "read units";
/// The service's own largest page of ids.
const MAX_IDS: usize = 100;
const MAX_MATCHES: usize = 10_000;
/// Ids travel in the address, so a long list is split.
const MAX_ID_BYTES: usize = 4000;
const READS: [&str; 5] = ["fetch", "list", "query", "records", "stats"];

/// Open the store behind `profile`. Nothing is sent yet.
pub fn open(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<Box<dyn DocStore>, StoreError> {
    let (origin, key) = target(profile, password)?;
    Ok(Box::new(Pinecone {
        control: Http::new(profile, origin, key.is_some())?,
        key,
        indexes: Mutex::new(HashMap::new()),
    }))
}

/// The statement that reads the first page of an index, or of a namespace
/// when `parent` names its index.
pub fn browse_statement(parent: Option<&str>, name: &str) -> String {
    match parent {
        Some(index) => format!("records {}", json!({"index": index, "namespace": name})),
        None => format!("records {}", json!({ "index": name })),
    }
}

/// The statement for a filled-in search form.
pub fn search_statement(search: &VectorSearch) -> String {
    let mut body = json!({
        "index": search.container,
        "topK": search.limit,
    });
    match &search.by {
        SearchBy::Vector(vector) => body["vector"] = vector_json(vector),
        SearchBy::Record(id) => body["id"] = id.trim().into(),
    }
    if let Some(namespace) = &search.namespace {
        body["namespace"] = namespace.as_str().into();
    }
    if let Some(filter) = &search.filter {
        body["filter"] = filter.clone();
    }
    format!("query {body}")
}

/// The control endpoint, and the key when it is the real service.
fn target(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<(Origin, Option<Secret>), StoreError> {
    let origin = if profile.server.trim().is_empty() {
        Origin::cloud(HOST)
    } else {
        Origin::of(profile, LOCAL_PORT)?
    };
    if origin.host == HOST {
        let key = secret(password)
            .ok_or_else(|| StoreError::SignIn("the Pinecone API key is missing".into()))?;
        return Ok((Origin::cloud(HOST), Some(key)));
    }
    if is_local_host(&origin.host) {
        return Ok((origin, None));
    }
    Err(StoreError::NotAllowed(format!(
        "{} is not the Pinecone endpoint or a local address, so SQLly sends it nothing",
        origin.host
    )))
}

/// Where an index answers. The service names the host, but the key goes only
/// to Pinecone's own domain, and a local mock is never left for the cloud.
fn index_origin(control: &Origin, real: bool, host: &str) -> Result<Origin, StoreError> {
    let bare = host
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if real {
        let labels_ok = bare
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'));
        if labels_ok && bare.ends_with(".pinecone.io") {
            return Ok(Origin::cloud(bare));
        }
        return Err(StoreError::NotAllowed(format!(
            "the index is at {bare}, which is not a Pinecone address, so SQLly does not send it the key"
        )));
    }
    let (name, port) = match bare.rsplit_once(':') {
        Some((name, port)) => (name.to_string(), port.parse::<u16>().ok()),
        None => (bare.clone(), None),
    };
    let mut origin = control.clone();
    match port {
        Some(port) if is_local_host(&name) => {
            origin.host = name;
            origin.port = port;
        }
        // The mock answers with example hosts; its data port is the next one.
        _ => origin.port = control.port.saturating_add(1),
    }
    Ok(origin)
}

fn read_statement(statement: &str) -> Result<Operation, StoreError> {
    parse_operation(statement).unwrap_or_else(|| {
        Err(StoreError::Failed(
            "write a Pinecone request as an operation and its JSON, such as records {\"index\": \"docs\"}"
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
enum Request {
    /// One request to the index.
    One { operation: String, call: Call },
    /// A page of ids, and then their records.
    Records {
        list: Call,
        namespace: Option<String>,
    },
}

fn build(
    mut operation: Operation,
    page: Option<&str>,
    limit: usize,
) -> Result<Request, StoreError> {
    let name = operation.name.clone();
    if matches!(name.as_str(), "list" | "records") {
        let namespace = operation.take_optional_text("namespace")?;
        let prefix = operation.take_optional_text("prefix")?;
        only_known(&name, &operation.body)?;
        let mut call = Call::new(Method::GET, ["vectors", "list"])
            .query("limit", limit.clamp(1, MAX_IDS).to_string());
        for (field, value) in [
            ("namespace", namespace.as_deref()),
            ("prefix", prefix.as_deref()),
            ("paginationToken", page),
        ] {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                call = call.query(field, value);
            }
        }
        return Ok(if name == "list" {
            Request::One {
                operation: name,
                call,
            }
        } else {
            Request::Records {
                list: call,
                namespace,
            }
        });
    }
    if page.is_some() {
        return Err(StoreError::Failed(format!("{name} has only one page")));
    }
    if name == "fetch" {
        let namespace = operation.take_optional_text("namespace")?;
        let ids: Vec<String> = match operation.body.remove("ids") {
            // One id that is not text refuses the request, or it would be
            // missing from the answer without a word.
            Some(Value::Array(ids)) => ids
                .iter()
                .map(|id| id.as_str().map(str::to_string))
                .collect::<Option<_>>()
                .unwrap_or_default(),
            _ => Vec::new(),
        };
        only_known(&name, &operation.body)?;
        if ids.is_empty() {
            return Err(StoreError::Failed(
                "fetch needs \"ids\" with a list of record ids as text".into(),
            ));
        }
        return Ok(Request::One {
            operation: name,
            call: fetch_call(&ids, namespace.as_deref()),
        });
    }
    let mut body = operation.body;
    let path: &[&str] = match name.as_str() {
        "query" => {
            // A search has no pages, so its own size is kept as asked.
            let size = body
                .get("topK")
                .and_then(Value::as_u64)
                .unwrap_or(limit.clamp(1, MAX_MATCHES) as u64);
            body.insert("topK".into(), size.into());
            body.entry("includeMetadata").or_insert(Value::Bool(true));
            &["query"]
        }
        "stats" => &["describe_index_stats"],
        "upsert" => &["vectors", "upsert"],
        "update" => &["vectors", "update"],
        "delete" => &["vectors", "delete"],
        _ => {
            return Err(StoreError::NotAllowed(format!(
                "SQLly does not run the Pinecone operation {name}"
            )));
        }
    };
    Ok(Request::One {
        operation: name,
        call: Call::new(Method::POST, path.iter().copied()).json(&Value::Object(body)),
    })
}

fn only_known(name: &str, body: &Map<String, Value>) -> Result<(), StoreError> {
    match body.keys().next() {
        Some(field) => Err(StoreError::Failed(format!("{name} has no \"{field}\""))),
        None => Ok(()),
    }
}

fn fetch_call(ids: &[String], namespace: Option<&str>) -> Call {
    let mut call = Call::new(Method::GET, ["vectors", "fetch"]);
    for id in ids {
        call = call.query("ids", id.as_str());
    }
    match namespace.filter(|name| !name.is_empty()) {
        Some(name) => call.query("namespace", name),
        None => call,
    }
}

/// `ids` in groups short enough for one address each.
fn id_groups(ids: Vec<String>) -> Vec<Vec<String>> {
    let mut groups: Vec<Vec<String>> = Vec::new();
    let mut bytes = 0;
    for id in ids {
        // Up to three bytes for each one once escaped.
        let size = id.len() * 3 + 5;
        match groups.last_mut() {
            Some(group) if bytes + size <= MAX_ID_BYTES => {
                bytes += size;
                group.push(id);
            }
            _ => {
                bytes = size;
                groups.push(vec![id]);
            }
        }
    }
    groups
}

fn units(body: &Value) -> Option<f64> {
    body.pointer("/usage/readUnits")?.as_f64()
}

fn cost(units: Option<f64>) -> Option<(f64, String)> {
    units.map(|units| (units, COST_UNIT.to_string()))
}

fn next_page(body: &Value) -> Option<String> {
    body.pointer("/pagination/next")?
        .as_str()
        .filter(|token| !token.is_empty())
        .map(str::to_string)
}

fn list(body: &Value, field: &str) -> Vec<Value> {
    body.get(field)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn records(body: &Value) -> Vec<Value> {
    body.get("vectors")
        .and_then(Value::as_object)
        .map(|vectors| vectors.values().cloned().collect())
        .unwrap_or_default()
}

fn read_page(operation: &str, body: &Value) -> Page {
    let documents = match operation {
        "query" => list(body, "matches"),
        "list" => list(body, "vectors"),
        "fetch" => records(body),
        _ => vec![body.clone()],
    };
    Page {
        documents,
        next: if operation == "list" {
            next_page(body)
        } else {
            None
        },
        cost: cost(units(body)),
    }
}

fn read_body(reply: &Reply) -> Result<Value, StoreError> {
    if reply.ok() {
        // A write may answer with nothing.
        return if reply.body.trim().is_empty() {
            Ok(json!({}))
        } else {
            reply.json()
        };
    }
    let message = parse_json(&reply.body)
        .ok()
        .and_then(|body| {
            let text = body
                .pointer("/error/message")
                .or_else(|| body.get("message"))?;
            Some(text.as_str()?.to_string())
        })
        .unwrap_or_else(|| plain_message(reply.status, &reply.body));
    Err(status_error(reply.status, message))
}

struct Pinecone {
    control: Http,
    /// `None` for a local mock, which is sent a made-up key.
    key: Option<Secret>,
    indexes: Mutex<HashMap<String, Arc<Http>>>,
}

impl Pinecone {
    async fn send(&self, http: &Http, call: Call) -> Result<Value, StoreError> {
        let key = self.key.as_ref().map_or("local", Secret::reveal);
        let call = call
            .header("api-key", key)
            .header("x-pinecone-api-version", API_VERSION);
        read_body(&http.send(call).await?)
    }

    fn index_http(&self, host: &str) -> Result<Arc<Http>, StoreError> {
        let real = self.key.is_some();
        let origin = index_origin(self.control.origin(), real, host)?;
        Ok(Arc::new(self.control.beside(origin, real)?))
    }

    async fn index(&self, name: &str) -> Result<Arc<Http>, StoreError> {
        if let Some(http) = self.indexes.lock().await.get(name) {
            return Ok(http.clone());
        }
        let indexes = self.index_list().await?;
        let host = indexes
            .iter()
            .find(|index| index["name"] == name)
            .ok_or_else(|| StoreError::NotFound(format!("there is no index {name}")))?
            .get("host")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                StoreError::Failed(format!("Pinecone gave no address for the index {name}"))
            })?;
        let http = self.index_http(host)?;
        self.indexes
            .lock()
            .await
            .insert(name.to_string(), http.clone());
        Ok(http)
    }

    async fn index_list(&self) -> Result<Vec<Value>, StoreError> {
        let body = self
            .send(&self.control, Call::new(Method::GET, ["indexes"]))
            .await?;
        Ok(list(&body, "indexes"))
    }

    async fn index_names(&self) -> Result<Vec<Container>, StoreError> {
        Ok(self
            .index_list()
            .await?
            .iter()
            .filter_map(|index| index.get("name")?.as_str())
            .map(|name| Container {
                name: name.to_string(),
                parent: None,
                kind: "index".into(),
            })
            .collect())
    }

    async fn namespaces(&self, index: &str) -> Result<Vec<Container>, StoreError> {
        let http = self.index(index).await?;
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        let mut token: Option<String> = None;
        loop {
            let mut call = Call::new(Method::GET, ["namespaces"]).query("limit", "100");
            if let Some(token) = &token {
                call = call.query("paginationToken", token.as_str());
            }
            let body = self.send(&http, call).await?;
            for namespace in list(&body, "namespaces") {
                if let Some(name) = namespace["name"].as_str() {
                    found.push(Container {
                        name: name.to_string(),
                        parent: Some(index.to_string()),
                        kind: "namespace".into(),
                    });
                }
            }
            match next_page(&body) {
                Some(next) if seen.insert(next.clone()) => token = Some(next),
                _ => return Ok(found),
            }
        }
    }

    async fn execute(&self, index: &str, request: Request) -> Result<Page, StoreError> {
        let http = self.index(index).await?;
        let (list_call, namespace) = match request {
            Request::One { operation, call } => {
                return Ok(read_page(&operation, &self.send(&http, call).await?));
            }
            Request::Records { list, namespace } => (list, namespace),
        };
        let listed = self.send(&http, list_call).await?;
        let ids = list(&listed, "vectors")
            .iter()
            .filter_map(|entry| entry.get("id")?.as_str().map(str::to_string))
            .collect();
        let mut documents = Vec::new();
        let mut spent = units(&listed);
        for group in id_groups(ids) {
            let body = self
                .send(&http, fetch_call(&group, namespace.as_deref()))
                .await?;
            documents.extend(records(&body));
            if let Some(more) = units(&body) {
                spent = Some(spent.unwrap_or_default() + more);
            }
        }
        Ok(Page {
            documents,
            next: next_page(&listed),
            cost: cost(spent),
        })
    }
}

#[async_trait]
impl DocStore for Pinecone {
    /// Indexes, or the namespaces of one.
    async fn containers(
        &self,
        parent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Container>, StoreError> {
        until_cancelled(cancel, async {
            match parent {
                None => self.index_names().await,
                Some(index) => self.namespaces(index).await,
            }
        })
        .await
    }

    fn effect(&self, statement: &str) -> Effect {
        read_statement(statement).map_or(Effect::Write, |operation| effect_of(&operation))
    }

    /// `database` is the index for a statement that names none.
    async fn run(
        &self,
        database: Option<&str>,
        statement: &str,
        page: Option<&str>,
        limit: usize,
        allow_writes: bool,
        cancel: &CancellationToken,
    ) -> Result<Page, StoreError> {
        let mut operation = read_statement(statement)?;
        gate(effect_of(&operation), allow_writes)?;
        let index = operation
            .take_optional_text("index")?
            .or_else(|| database.map(str::to_string))
            .ok_or_else(|| StoreError::Failed(format!("{} needs \"index\"", operation.name)))?;
        let request = build(operation, page, limit)?;
        until_cancelled(cancel, self.execute(&index, request)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::test_profile;
    use reqwest::header::HeaderMap;

    fn call(statement: &str, page: Option<&str>, limit: usize) -> Call {
        match build(read_statement(statement).unwrap(), page, limit).unwrap() {
            Request::One { call, .. } => call,
            Request::Records { list, .. } => list,
        }
    }

    #[test]
    fn the_key_goes_only_to_pinecone() {
        let (origin, key) = target(&test_profile("", ""), Some("real")).unwrap();
        assert_eq!(origin, Origin::cloud(HOST));
        assert_eq!(key.unwrap().reveal(), "real");
        let (_, key) = target(&test_profile("http://localhost:5080", ""), Some("real")).unwrap();
        assert!(key.is_none());
        assert!(target(&test_profile("api.pinecone.io.evil.com", ""), Some("real")).is_err());
        assert!(matches!(
            target(&test_profile("", ""), None),
            Err(StoreError::SignIn(_))
        ));

        let cloud = Origin::cloud(HOST);
        let host = "movie-recommendations-c01b5b5.svc.aped-4627-b74a.pinecone.io";
        assert_eq!(
            index_origin(&cloud, true, host).unwrap(),
            Origin::cloud(host)
        );
        for bad in [
            "evil.com",
            "pinecone.io.evil.com",
            "evil.com/x.pinecone.io",
            "localhost:1",
        ] {
            assert!(index_origin(&cloud, true, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_local_mock_is_never_left_for_the_cloud() {
        let control = Origin {
            https: false,
            host: "localhost".into(),
            port: 5080,
        };
        let canned = index_origin(&control, false, "x-1.svc.y.pinecone.io").unwrap();
        assert_eq!((canned.host.as_str(), canned.port), ("localhost", 5081));
        let named = index_origin(&control, false, "http://localhost:5090").unwrap();
        assert_eq!((named.host.as_str(), named.port), ("localhost", 5090));
    }

    #[test]
    fn a_form_becomes_an_editable_search() {
        let mut search = VectorSearch {
            container: "docs".into(),
            namespace: Some("example-namespace".into()),
            by: SearchBy::Record("rec-1".into()),
            filter: Some(json!({"year": {"$eq": 2019}})),
            limit: 10,
        };
        let mut operation = read_statement(&search_statement(&search)).unwrap();
        assert_eq!(operation.take_text("index").unwrap(), "docs");
        let Request::One { call, .. } = build(operation, None, 50).unwrap() else {
            panic!("a search is one request");
        };
        assert_eq!(call.path, ["query"]);
        assert_eq!(
            parse_json(&call.body.unwrap()).unwrap(),
            json!({
                "id": "rec-1", "namespace": "example-namespace", "topK": 10,
                "filter": {"year": {"$eq": 2019}}, "includeMetadata": true
            })
        );
        search.by = SearchBy::Vector(vec![0.5]);
        let operation = read_statement(&search_statement(&search)).unwrap();
        assert_eq!(operation.body["vector"], json!([0.5]));
        assert!(!operation.body.contains_key("id"));
    }

    #[test]
    fn a_listing_uses_the_services_token() {
        let made = call(
            "list {\"namespace\":\"a b\",\"prefix\":\"doc#\"}",
            Some("Tm=="),
            500,
        );
        let url = made.url(&Origin::cloud("i.svc.pinecone.io")).unwrap();
        assert_eq!(
            url.query(),
            Some("limit=100&namespace=a+b&prefix=doc%23&paginationToken=Tm%3D%3D")
        );
        let body = json!({"vectors": [{"id": "a"}], "pagination": {"next": "Tm=="},
            "usage": {"readUnits": 1}});
        let page = read_page("list", &body);
        assert_eq!(page.next.as_deref(), Some("Tm=="));
        assert_eq!(page.cost, Some((1.0, "read units".into())));
        assert!(
            build(
                read_statement("query {\"id\":\"a\"}").unwrap(),
                Some("x"),
                5
            )
            .is_err()
        );
        assert!(build(read_statement("list {\"filter\":{}}").unwrap(), None, 5).is_err());
    }

    /// The reply in the "Search with a vector" reference.
    #[test]
    fn matches_and_records_are_read() {
        let body = json!({"matches": [{"id": "example-vector-1", "score": 0.08,
            "metadata": {"genre": "documentary", "year": 2019}}],
            "namespace": "example-namespace", "usage": {"readUnits": 5, "egressBytes": 1024}});
        let page = read_page("query", &body);
        assert_eq!(page.documents[0]["metadata"]["year"], 2019);
        assert_eq!(page.cost.unwrap().0, 5.0);
        let body = json!({"vectors": {"a": {"id": "a", "values": [1.0]}}});
        let page = read_page("fetch", &body);
        assert_eq!(page.documents, [json!({"id": "a", "values": [1.0]})]);
        assert_eq!(page.cost, None);
    }

    /// Paths of the service's own API description for 2026-10.
    #[test]
    fn requests_go_to_the_documented_paths() {
        for (statement, path) in [
            ("query {}", "/query"),
            ("stats {}", "/describe_index_stats"),
            ("upsert {}", "/vectors/upsert"),
            ("update {}", "/vectors/update"),
            ("delete {}", "/vectors/delete"),
        ] {
            let made = call(statement, None, 5);
            assert_eq!(made.method, Method::POST);
            assert_eq!(made.url(&Origin::cloud(HOST)).unwrap().path(), path);
        }
        let made = call("fetch {\"ids\":[\"a\"]}", None, 5);
        assert_eq!(made.method, Method::GET);
        assert_eq!(
            made.url(&Origin::cloud(HOST)).unwrap().path(),
            "/vectors/fetch"
        );
        let mixed = read_statement("fetch {\"ids\":[\"a\",1]}").unwrap();
        assert!(build(mixed, None, 5).is_err());
    }

    #[test]
    fn long_id_lists_are_split_and_none_is_lost() {
        let ids: Vec<String> = (0..100).map(|n| format!("{n:0>500}")).collect();
        let groups = id_groups(ids.clone());
        assert!(groups.len() > 1);
        assert_eq!(groups.concat(), ids);
        assert!(id_groups(Vec::new()).is_empty());
    }

    #[test]
    fn anything_not_proven_to_read_is_a_write() {
        let effect = |text: &str| {
            read_statement(text).map_or(Effect::Write, |operation| effect_of(&operation))
        };
        assert_eq!(effect("records {\"index\":\"a\"}"), Effect::Read);
        for write in [
            "delete {\"deleteAll\":true}",
            "upsert {}",
            "createIndex {}",
            "",
            "query",
        ] {
            assert_eq!(effect(write), Effect::Write, "{write}");
        }
        assert!(matches!(
            build(read_statement("createIndex {}").unwrap(), None, 1),
            Err(StoreError::NotAllowed(_))
        ));
    }

    #[test]
    fn errors_may_be_plain_text() {
        let reply = |status, body: &str| Reply {
            status,
            headers: HeaderMap::new(),
            body: body.to_string(),
        };
        assert_eq!(
            read_body(&reply(401, "Unauthorized")),
            Err(StoreError::SignIn("Unauthorized (status 401)".into()))
        );
        assert_eq!(
            read_body(&reply(400, "{\"error\":{\"message\":\"bad\"}}")),
            Err(StoreError::Failed("bad".into()))
        );
        assert_eq!(read_body(&reply(200, "")), Ok(json!({})));
    }
}
