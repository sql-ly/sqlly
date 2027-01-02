//! Azure Cosmos DB for NoSQL over its REST API, and its emulator.
//!
//! A query is Cosmos DB SQL after comment lines that say where it runs:
//!
//! ```sql
//! -- container: orders
//! -- partition key: "acme"
//! SELECT * FROM c WHERE c.total > 10
//! ```
//!
//! `-- cross partition` in place of the key asks every partition. Single
//! documents are `ReadDocument {json}`, `UpsertDocument {json}` and so on.

use std::collections::BTreeSet;
use std::sync::{PoisonError, RwLock};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Method;
use serde_json::{Value, json};
use sha2::Sha256;
use sqlly_core::ConnectionProfile;
use tokio_util::sync::CancellationToken;

use crate::shared::{
    Call, Http, Lexer, Operation, Origin, Reply, Secret, Token, calls_any, gate, is_local_host,
    json_text, parse_json, parse_operation, plain_message, secret, single_select, status_error,
    until_cancelled,
};
use crate::{Container, DocStore, Effect, Page, StoreError};

const COST_UNIT: &str = "request units";
const API_VERSION: &str = "2018-12-31";
const LOCAL_PORT: u16 = 8081;
const MAX_PAGE: usize = 1000;
/// The key every emulator ships with. Public, and the only one it is sent.
const EMULATOR_KEY: &str =
    "C2y6yDjf5/R+ob0N8A7Cgv30VRDJIWEHLM+4QDU5DE2nQ9nDuVTqobD4b8mGGyPMbIZnqyMsEcaGQy67XIw/Jw==";
const LEXER: Lexer = Lexer {
    backslash: true,
    slash_comments: false,
    dollar_quotes: false,
};

/// Open the store behind `profile`. Nothing is sent yet.
pub fn open(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<Box<dyn DocStore>, StoreError> {
    let (origin, credential) = target(profile, password)?;
    let cloud = origin.https && !is_local_host(&origin.host);
    Ok(Box::new(Cosmos {
        http: Http::new(profile, origin, cloud)?,
        credential: RwLock::new(credential),
        database: profile
            .database
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_string),
    }))
}

/// The statement that reads the first page of a container.
pub fn browse_statement(_parent: Option<&str>, name: &str) -> String {
    format!("-- container: {name}\n-- cross partition\nSELECT * FROM c")
}

#[derive(Clone, Debug)]
enum Credential {
    /// An account key, base64.
    Key(Secret),
    /// A token made elsewhere, sent as it is.
    Resource(Secret),
    Entra(Secret),
}

fn is_cosmos_host(host: &str) -> bool {
    [
        ".documents.azure.com",
        ".documents.azure.us",
        ".documents.azure.cn",
    ]
    .iter()
    .filter_map(|suffix| host.strip_suffix(suffix))
    .any(|account| {
        !account.is_empty()
            && account
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn target(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<(Origin, Credential), StoreError> {
    let origin = Origin::of(profile, LOCAL_PORT)?;
    if is_cosmos_host(&origin.host) {
        let credential = if let Some(key) = secret(password) {
            if key.reveal().starts_with("type=resource") {
                Credential::Resource(key)
            } else {
                Credential::Key(key)
            }
        } else if let Some(token) = secret(profile.runtime_entra_access_token.as_deref()) {
            Credential::Entra(token)
        } else {
            return Err(StoreError::SignIn(
                "Cosmos DB needs an account key or a Microsoft Entra sign-in".into(),
            ));
        };
        return Ok((Origin::cloud(origin.host), credential));
    }
    if is_local_host(&origin.host) {
        return Ok((origin, Credential::Key(Secret::new(EMULATOR_KEY))));
    }
    Err(StoreError::NotAllowed(format!(
        "{} is not a Cosmos DB endpoint or a local address, so SQLly sends it nothing",
        origin.host
    )))
}

/// The `authorization` header for one request.
fn authorization(
    credential: &Credential,
    verb: &str,
    resource: &str,
    link: &str,
    date: &str,
) -> Result<String, StoreError> {
    let token = match credential {
        Credential::Resource(token) => token.reveal().to_string(),
        Credential::Entra(token) => format!("type=aad&ver=1.0&sig={}", token.reveal()),
        Credential::Key(key) => {
            let bad = || StoreError::SignIn("the Cosmos DB key is not valid base64".into());
            let key = STANDARD.decode(key.reveal()).map_err(|_| bad())?;
            let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(&key).map_err(|_| bad())?;
            let text = format!(
                "{}\n{resource}\n{link}\n{}\n\n",
                verb.to_ascii_lowercase(),
                date.to_ascii_lowercase()
            );
            mac.update(text.as_bytes());
            let signature = STANDARD.encode(mac.finalize().into_bytes());
            format!("type=master&ver=1.0&sig={signature}")
        }
    };
    Ok(url::form_urlencoded::byte_serialize(token.as_bytes()).collect())
}

/// Which partitions a query reads.
#[derive(Clone, Debug, PartialEq)]
enum Partition {
    One(Vec<Value>),
    All,
}

#[derive(Clone, Debug, PartialEq)]
enum Request {
    Query {
        container: String,
        partition: Partition,
        sql: String,
        parameters: Value,
    },
    Read {
        container: String,
        key: Vec<Value>,
        id: String,
    },
    Create {
        container: String,
        key: Vec<Value>,
        document: Value,
        upsert: bool,
    },
    Replace {
        container: String,
        key: Vec<Value>,
        id: String,
        document: Value,
    },
    Delete {
        container: String,
        key: Vec<Value>,
        id: String,
    },
}

impl Request {
    fn effect(&self) -> Effect {
        match self {
            Request::Query { sql, .. } if single_select(LEXER, sql, &[]).is_some() => Effect::Read,
            Request::Read { .. } => Effect::Read,
            _ => Effect::Write,
        }
    }
}

/// A partition key as the service wants it: a list, one value per level.
fn key_list(value: Value) -> Vec<Value> {
    match value {
        Value::Array(levels) => levels,
        single => vec![single],
    }
}

fn read_statement(statement: &str) -> Result<Request, StoreError> {
    if let Some(operation) = parse_operation(statement) {
        return read_operation(operation?);
    }
    let mut container = None;
    let mut partition = None;
    let mut rest = statement.trim_start();
    while let Some(comment) = rest.strip_prefix("--") {
        let (line, after) = comment.split_once('\n').unwrap_or((comment, ""));
        let line = line.trim();
        let (name, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "container" => container = Some(value.to_string()),
            "partition key" => {
                let key = parse_json(value).map_err(|_| {
                    StoreError::Failed(
                        "write the partition key as JSON, such as \"acme\", 7 or [\"acme\", \"eu\"]"
                            .into(),
                    )
                })?;
                partition = Some(Partition::One(key_list(key)));
            }
            "cross partition" => partition = Some(Partition::All),
            _ => {}
        }
        rest = after.trim_start();
    }
    query(container, partition, rest.trim_end().to_string(), json!([]))
}

fn query(
    container: Option<String>,
    partition: Option<Partition>,
    sql: String,
    parameters: Value,
) -> Result<Request, StoreError> {
    let container = container.filter(|name| !name.is_empty()).ok_or_else(|| {
        StoreError::Failed("name the container on the first line: -- container: orders".into())
    })?;
    let partition = partition.ok_or_else(|| {
        StoreError::NotAllowed(
            "this query would ask every partition; add the line -- partition key: \"value\", or the line -- cross partition to run it anyway"
                .into(),
        )
    })?;
    if sql.is_empty() {
        return Err(StoreError::Failed("the query is empty".into()));
    }
    Ok(Request::Query {
        container,
        partition,
        sql,
        parameters,
    })
}

fn read_operation(mut operation: Operation) -> Result<Request, StoreError> {
    let name = operation.name.clone();
    let container = operation.take_text("container")?;
    let key = operation.body.remove("partitionKey").map(key_list);
    let request = match name.as_str() {
        "Query" => {
            let all = operation.body.remove("crossPartition") == Some(Value::Bool(true));
            let partition = key.map(Partition::One).or(all.then_some(Partition::All));
            let sql = operation.take_text("query")?;
            let parameters = operation
                .body
                .remove("parameters")
                .unwrap_or_else(|| json!([]));
            query(
                Some(container),
                partition,
                sql.trim().to_string(),
                parameters,
            )?
        }
        "ReadDocument" | "CreateDocument" | "UpsertDocument" | "ReplaceDocument"
        | "DeleteDocument" => {
            let key =
                key.ok_or_else(|| StoreError::Failed(format!("{name} needs \"partitionKey\"")))?;
            let mut document = || match operation.body.remove("document") {
                Some(document @ Value::Object(_)) => Ok(document),
                _ => Err(StoreError::Failed(format!(
                    "{name} needs \"document\" with a JSON object"
                ))),
            };
            match name.as_str() {
                "CreateDocument" | "UpsertDocument" => Request::Create {
                    container,
                    key,
                    document: document()?,
                    upsert: name == "UpsertDocument",
                },
                "ReplaceDocument" => Request::Replace {
                    container,
                    key,
                    document: document()?,
                    id: operation.take_text("id")?,
                },
                "ReadDocument" => Request::Read {
                    container,
                    key,
                    id: operation.take_text("id")?,
                },
                _ => Request::Delete {
                    container,
                    key,
                    id: operation.take_text("id")?,
                },
            }
        }
        _ => {
            return Err(StoreError::NotAllowed(format!(
                "SQLly does not run the Cosmos DB operation {name}"
            )));
        }
    };
    // A misspelt field would otherwise change nothing without a word.
    match operation.body.keys().next() {
        Some(field) => Err(StoreError::Failed(format!("{name} has no \"{field}\""))),
        None => Ok(request),
    }
}

/// JSON for an HTTP header, which must be plain ASCII.
fn header_json(value: &[Value]) -> String {
    let mut out = String::new();
    for c in json_text(&Value::Array(value.to_vec())).chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for unit in c.encode_utf16(&mut [0; 2]) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

/// A call with the resource type and link its signature covers.
#[derive(Debug, PartialEq)]
struct Signed {
    call: Call,
    resource: &'static str,
    link: String,
}

fn build(database: &str, request: &Request, page: Option<&str>, limit: usize) -> Signed {
    let docs = |container: &str| {
        vec![
            "dbs".to_string(),
            database.to_string(),
            "colls".to_string(),
            container.to_string(),
            "docs".to_string(),
        ]
    };
    let parent = |container: &str| format!("dbs/{database}/colls/{container}");
    let one = |method: Method, container: &str, key: &[Value], id: &str| {
        let mut path = docs(container);
        path.push(id.to_string());
        Signed {
            call: Call::new(method, path).header("x-ms-documentdb-partitionkey", header_json(key)),
            resource: "docs",
            link: format!("{}/docs/{id}", parent(container)),
        }
    };
    match request {
        Request::Query {
            container,
            partition,
            sql,
            parameters,
        } => {
            let mut call = Call::new(Method::POST, docs(container))
                .header("content-type", "application/query+json")
                .header("x-ms-documentdb-isquery", "True")
                .header("x-ms-max-item-count", limit.clamp(1, MAX_PAGE).to_string());
            call = match partition {
                Partition::One(key) => {
                    call.header("x-ms-documentdb-partitionkey", header_json(key))
                }
                Partition::All => call.header("x-ms-documentdb-query-enablecrosspartition", "True"),
            };
            if let Some(token) = page {
                call = call.header("x-ms-continuation", token);
            }
            call.body = Some(json_text(&json!({"query": sql, "parameters": parameters})));
            Signed {
                call,
                resource: "docs",
                link: parent(container),
            }
        }
        Request::Create {
            container,
            key,
            document,
            upsert,
        } => {
            let mut call = Call::new(Method::POST, docs(container))
                .header("x-ms-documentdb-partitionkey", header_json(key))
                .json(document);
            if *upsert {
                call = call.header("x-ms-documentdb-is-upsert", "True");
            }
            Signed {
                call,
                resource: "docs",
                link: parent(container),
            }
        }
        Request::Read { container, key, id } => one(Method::GET, container, key, id),
        Request::Delete { container, key, id } => one(Method::DELETE, container, key, id),
        Request::Replace {
            container,
            key,
            id,
            document,
        } => {
            let mut signed = one(Method::PUT, container, key, id);
            signed.call = signed.call.json(document);
            signed
        }
    }
}

fn charge(reply: &Reply) -> Option<(f64, String)> {
    let units = reply.header("x-ms-request-charge")?.parse().ok()?;
    Some((units, COST_UNIT.to_string()))
}

fn service_error(reply: &Reply) -> StoreError {
    let parsed = parse_json(&reply.body).unwrap_or_default();
    let message = match parsed.get("message").and_then(Value::as_str) {
        Some(text) if text.contains("can not be directly served by the gateway") => {
            return StoreError::Failed(
                "Cosmos DB's HTTP API does not merge ORDER BY, TOP, OFFSET, DISTINCT, GROUP BY or totals across partitions; name one partition key, or leave that part out"
                    .into(),
            );
        }
        // The service adds an activity id and its own version on later lines.
        Some(text) => text.lines().next().unwrap_or(text).to_string(),
        None => plain_message(reply.status, &reply.body),
    };
    status_error(reply.status, message)
}

/// Whether a query's answer is only right when it is read to the end. The
/// service works these out page by page and leaves joining them to the caller,
/// so `DISTINCT` too would repeat values.
fn needs_every_page(sql: &str) -> bool {
    const TOTALS: [&str; 8] = [
        "AVG", "COUNT", "COUNTIF", "MAKELIST", "MAKESET", "MAX", "MIN", "SUM",
    ];
    LEXER.tokens(sql).is_none_or(|tokens| {
        let word = |text: &str| tokens.contains(&Token::Word(text.into()));
        calls_any(&tokens, &TOTALS) || word("GROUP") || word("DISTINCT")
    })
}

fn read_reply(request: &Request, reply: &Reply) -> Result<Page, StoreError> {
    if !reply.ok() {
        return Err(service_error(reply));
    }
    let cost = charge(reply);
    let Request::Query { sql, .. } = request else {
        let documents = if reply.body.trim().is_empty() {
            Vec::new()
        } else {
            vec![reply.json()?]
        };
        return Ok(Page {
            documents,
            next: None,
            cost,
        });
    };
    let next = reply.header("x-ms-continuation").map(str::to_string);
    if next.is_some() && needs_every_page(sql) {
        let spent = cost.map_or(0.0, |(units, _)| units);
        return Err(StoreError::Failed(format!(
            "Cosmos DB stopped before the total or DISTINCT list was complete, so SQLly does not show the partial one; add a filter that reads fewer documents ({spent} request units were used)"
        )));
    }
    Ok(Page {
        documents: list(&reply.json()?, "Documents"),
        next,
        cost,
    })
}

fn list(body: &Value, field: &str) -> Vec<Value> {
    body.get(field)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

struct Cosmos {
    http: Http,
    credential: RwLock<Credential>,
    database: Option<String>,
}

impl Cosmos {
    async fn send(&self, signed: Signed) -> Result<Reply, StoreError> {
        let date = chrono::Utc::now()
            .format("%a, %d %b %Y %H:%M:%S GMT")
            .to_string();
        let authorization = authorization(
            &self
                .credential
                .read()
                .unwrap_or_else(PoisonError::into_inner),
            signed.call.method.as_str(),
            signed.resource,
            &signed.link,
            &date,
        )?;
        let call = signed
            .call
            .header("accept", "application/json")
            .header("authorization", authorization)
            .header("x-ms-date", date)
            .header("x-ms-version", API_VERSION);
        self.http.send(call).await
    }

    /// Every database, or every container of one. Listing reads metadata only.
    async fn names(&self, database: Option<&str>) -> Result<Vec<Container>, StoreError> {
        let (path, resource, link, field, kind) = match database {
            None => (vec!["dbs"], "dbs", String::new(), "Databases", "database"),
            Some(name) => (
                vec!["dbs", name, "colls"],
                "colls",
                format!("dbs/{name}"),
                "DocumentCollections",
                "container",
            ),
        };
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        let mut token: Option<String> = None;
        loop {
            let mut call = Call::new(Method::GET, path.iter().copied());
            if let Some(token) = &token {
                call = call.header("x-ms-continuation", token.as_str());
            }
            let reply = self
                .send(Signed {
                    call,
                    resource,
                    link: link.clone(),
                })
                .await?;
            if !reply.ok() {
                return Err(service_error(&reply));
            }
            for entry in list(&reply.json()?, field) {
                if let Some(name) = entry["id"].as_str() {
                    found.push(Container {
                        name: name.to_string(),
                        parent: database.map(str::to_string),
                        kind: kind.to_string(),
                    });
                }
            }
            match reply.header("x-ms-continuation").map(str::to_string) {
                Some(next) if seen.insert(next.clone()) => token = Some(next),
                _ => return Ok(found),
            }
        }
    }
}

#[async_trait]
impl DocStore for Cosmos {
    fn keep_signed_in(&self, profile: &ConnectionProfile) {
        let Some(token) = secret(profile.runtime_entra_access_token.as_deref()) else {
            return;
        };
        let mut credential = self
            .credential
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        // A key does not run out, and stays what the connection signs with.
        if matches!(*credential, Credential::Entra(_)) {
            *credential = Credential::Entra(token);
        }
    }

    async fn containers(
        &self,
        parent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Container>, StoreError> {
        until_cancelled(cancel, self.names(parent)).await
    }

    fn effect(&self, statement: &str) -> Effect {
        read_statement(statement).map_or(Effect::Write, |request| request.effect())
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
        let request = read_statement(statement)?;
        gate(request.effect(), allow_writes)?;
        let database = database
            .or(self.database.as_deref())
            .ok_or_else(|| StoreError::Failed("choose a Cosmos DB database first".into()))?;
        let signed = build(database, &request, page, limit);
        until_cancelled(cancel, async {
            read_reply(&request, &self.send(signed).await?)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{exact_number, test_profile};
    use reqwest::header::{HeaderMap, HeaderValue};

    fn header<'a>(signed: &'a Signed, name: &str) -> Option<&'a str> {
        signed
            .call
            .headers
            .iter()
            .find(|(have, _)| have == name)
            .map(|(_, value)| value.as_str())
    }

    fn reply(status: u16, headers: &[(&'static str, &'static str)], body: &str) -> Reply {
        let mut map = HeaderMap::new();
        for &(name, value) in headers {
            map.insert(name, HeaderValue::from_static(value));
        }
        Reply {
            status,
            headers: map,
            body: body.to_string(),
        }
    }

    /// The worked example in "Access control on Azure Cosmos DB resources".
    #[test]
    fn the_key_signature_matches_the_documented_example() {
        let key = Credential::Key(Secret::new(
            "dsZQi3KtZmCv1ljt3VNWNm7sQUF1y5rJfC6kv5JiwvW0EndXdDku/dkKBp8/ufDToSxLzR4y+O/0H/t4bQtVNw==",
        ));
        let made = authorization(
            &key,
            "GET",
            "dbs",
            "dbs/ToDoList",
            "Thu, 27 Apr 2017 00:51:12 GMT",
        )
        .unwrap();
        assert_eq!(
            made,
            "type%3Dmaster%26ver%3D1.0%26sig%3Dc09PEVJrgp2uQRkr934kFbTqhByc7TVr3OHyqlu%2Bc%2Bc%3D"
        );
        let entra = Credential::Entra(Secret::new("a.b-c"));
        assert_eq!(
            authorization(&entra, "GET", "dbs", "", "").unwrap(),
            "type%3Daad%26ver%3D1.0%26sig%3Da.b-c"
        );
        let broken = Credential::Key(Secret::new("not base64!"));
        let error = authorization(&broken, "GET", "dbs", "", "").unwrap_err();
        assert!(!error.to_string().contains("not base64!"));
    }

    #[test]
    fn a_real_key_goes_only_to_cosmos_db() {
        let cloud = test_profile("https://shop.documents.azure.com:443/", "");
        let (origin, credential) = target(&cloud, Some("cmVhbA==")).unwrap();
        assert_eq!((origin.https, origin.port), (true, 443));
        assert!(matches!(credential, Credential::Key(key) if key.reveal() == "cmVhbA=="));
        for local in [
            "https://localhost:8081",
            "http://localhost:8081",
            "cosmos:8081",
        ] {
            let (_, credential) = target(&test_profile(local, ""), Some("cmVhbA==")).unwrap();
            assert!(matches!(credential, Credential::Key(key) if key.reveal() == EMULATOR_KEY));
        }
        for stranger in [
            "shop.documents.azure.com.evil.com",
            "a.b.documents.azure.com",
            "documents.azure.com",
            "shop.mongo.cosmos.azure.com",
        ] {
            let refused = target(&test_profile(stranger, ""), Some("cmVhbA=="));
            assert!(
                matches!(refused, Err(StoreError::NotAllowed(_))),
                "{stranger}"
            );
        }
        assert!(matches!(target(&cloud, None), Err(StoreError::SignIn(_))));
    }

    #[test]
    fn a_query_says_where_it_runs() {
        let request = read_statement(
            "-- container: Families\n-- partition key: \"Åse\"\n-- note\nSELECT * FROM c",
        )
        .unwrap();
        let signed = build("shop", &request, Some("tok"), 25);
        assert_eq!(
            signed.call.path,
            ["dbs", "shop", "colls", "Families", "docs"]
        );
        assert_eq!(signed.link, "dbs/shop/colls/Families");
        assert_eq!(
            header(&signed, "content-type"),
            Some("application/query+json")
        );
        assert_eq!(
            header(&signed, "x-ms-documentdb-partitionkey"),
            Some("[\"\\u00c5se\"]")
        );
        assert_eq!(header(&signed, "x-ms-max-item-count"), Some("25"));
        assert_eq!(header(&signed, "x-ms-continuation"), Some("tok"));
        assert_eq!(
            header(&signed, "x-ms-documentdb-query-enablecrosspartition"),
            None
        );
        let body = parse_json(signed.call.body.as_deref().unwrap()).unwrap();
        assert_eq!(body, json!({"query": "SELECT * FROM c", "parameters": []}));
    }

    #[test]
    fn every_partition_is_read_only_when_asked() {
        assert!(matches!(
            read_statement("-- container: a\nSELECT * FROM c"),
            Err(StoreError::NotAllowed(_))
        ));
        assert!(read_statement("SELECT * FROM c").is_err());
        let asked = read_statement(&browse_statement(Some("shop"), "a")).unwrap();
        assert_eq!(
            header(
                &build("shop", &asked, None, 5),
                "x-ms-documentdb-query-enablecrosspartition"
            ),
            Some("True")
        );
    }

    #[test]
    fn anything_not_proven_to_read_is_a_write() {
        let effect =
            |text: &str| read_statement(text).map_or(Effect::Write, |request| request.effect());
        let query = |sql: &str| format!("-- container: a\n-- cross partition\n{sql}");
        assert_eq!(effect(&query("SELECT 'a\\'; DROP' FROM c")), Effect::Read);
        assert_eq!(effect(&query("SELECT 1; SELECT 2")), Effect::Write);
        assert_eq!(effect(&query("DELETE FROM c")), Effect::Write);
        assert_eq!(effect(&query("SELECT 'open")), Effect::Write);
        assert_eq!(
            effect("ReadDocument {\"container\":\"a\",\"partitionKey\":1,\"id\":\"x\"}"),
            Effect::Read
        );
        for write in [
            "UpsertDocument {\"container\":\"a\",\"partitionKey\":1,\"document\":{}}",
            "DeleteDocument {\"container\":\"a\",\"partitionKey\":1,\"id\":\"x\"}",
            "DeleteContainer {\"container\":\"a\"}",
            "",
        ] {
            assert_eq!(effect(write), Effect::Write, "{write}");
        }
    }

    #[test]
    fn documents_are_written_with_all_their_digits() {
        let request = read_statement(
            "UpsertDocument {\"container\":\"a\",\"partitionKey\":[\"x\",\"y\"],\"document\":{\"id\":\"1\",\"n\":12345678901234567890123}}",
        )
        .unwrap();
        let signed = build("shop", &request, None, 1);
        assert_eq!(header(&signed, "x-ms-documentdb-is-upsert"), Some("True"));
        assert_eq!(
            header(&signed, "x-ms-documentdb-partitionkey"),
            Some("[\"x\",\"y\"]")
        );
        assert!(
            signed
                .call
                .body
                .unwrap()
                .contains("\"n\":12345678901234567890123")
        );
        let replace = read_statement(
            "ReplaceDocument {\"container\":\"a\",\"partitionKey\":1,\"id\":\"1\",\"document\":{\"id\":\"1\"}}",
        )
        .unwrap();
        let signed = build("shop", &replace, None, 1);
        assert_eq!(signed.call.method, Method::PUT);
        assert_eq!(signed.link, "dbs/shop/colls/a/docs/1");
        assert!(
            read_statement(
                "DeleteDocument {\"container\":\"a\",\"partitionKey\":1,\"id\":\"1\",\"ifMatch\":\"x\"}"
            )
            .is_err()
        );
    }

    #[test]
    fn a_page_has_its_charge_and_cursor() {
        let request = read_statement(&browse_statement(None, "Families")).unwrap();
        let page = read_reply(
            &request,
            &reply(
                200,
                &[("x-ms-request-charge", "12.38"), ("x-ms-continuation", "+RID:1")],
                "{\"_rid\":\"1KtjAImkcgw=\",\"Documents\":[{\"id\":\"AndersenFamily\",\"n\":0.12345678901234567891}],\"_count\":1}",
            ),
        )
        .unwrap();
        assert_eq!(page.documents[0]["id"], "AndersenFamily");
        assert_eq!(
            exact_number(&page.documents[0]["n"]),
            Some("0.12345678901234567891")
        );
        assert_eq!(page.next.as_deref(), Some("+RID:1"));
        assert_eq!(page.cost, Some((12.38, "request units".into())));
    }

    #[test]
    fn a_partial_total_is_not_shown() {
        let request =
            read_statement("-- container: a\n-- partition key: 1\nSELECT VALUE COUNT(1) FROM c")
                .unwrap();
        let body = "{\"Documents\":[17]}";
        assert!(read_reply(&request, &reply(200, &[("x-ms-continuation", "t")], body)).is_err());
        assert!(read_reply(&request, &reply(200, &[], body)).is_ok());
        for sql in [
            "SELECT DISTINCT c.city FROM c",
            "SELECT COUNTIF(c.done) FROM c",
            "SELECT c.city FROM c GROUP BY c.city",
        ] {
            assert!(needs_every_page(sql), "{sql}");
        }
        assert!(!needs_every_page("SELECT c.count, 'DISTINCT' FROM c"));
    }

    #[test]
    fn a_query_may_build_an_object() {
        let request = read_statement(
            "-- container: a\n-- partition key: 1\nSELECT {\"id\": c.id} AS o FROM c",
        )
        .unwrap();
        assert_eq!(request.effect(), Effect::Read);
        assert!(
            matches!(request, Request::Query { sql, .. } if sql == "SELECT {\"id\": c.id} AS o FROM c")
        );
    }

    #[test]
    fn errors_keep_their_meaning() {
        let body = "{\"code\":\"BadRequest\",\"message\":\"The provided cross partition query can not be directly served by the gateway. \\r\\nThis\"}";
        let error = service_error(&reply(400, &[], body)).to_string();
        assert!(error.contains("partition key"));
        assert!(matches!(
            service_error(&reply(429, &[], "")),
            StoreError::Throttled(_)
        ));
        assert!(matches!(
            service_error(&reply(401, &[], "")),
            StoreError::SignIn(_)
        ));
        assert!(matches!(
            service_error(&reply(404, &[], "")),
            StoreError::NotFound(_)
        ));
    }
}
