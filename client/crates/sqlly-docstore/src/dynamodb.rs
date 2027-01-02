//! Amazon DynamoDB over its JSON API, and DynamoDB Local.
//!
//! A statement is PartiQL, or a DynamoDB operation with its JSON request:
//! `Scan {"TableName": "Music"}`. One run sends one request.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use reqwest::Method;
use serde_json::{Map, Value, json};
use sqlly_core::{AuthenticationType, ConnectionProfile};
use tokio_util::sync::CancellationToken;

use crate::cloud::{self, AwsCall, AwsIdentity, CloudSignIn};
use crate::shared::{
    Call, Http, Lexer, Operation, Origin, Reply, Secret, gate, is_local_host, number_value,
    parse_json, parse_operation, plain_message, read_cursor, secret, single_select, status_error,
    unclear, until_cancelled,
};
use crate::{Container, DocStore, Effect, Page, StoreError};

const COST_UNIT: &str = "capacity units";
const LOCAL_PORT: u16 = 8000;
const MAX_PAGE: usize = 1000;

const READS: [&str; 8] = [
    "BatchGetItem",
    "DescribeTable",
    "DescribeTimeToLive",
    "GetItem",
    "ListTables",
    "Query",
    "Scan",
    "TransactGetItems",
];
const WRITES: [&str; 5] = [
    "BatchWriteItem",
    "DeleteItem",
    "PutItem",
    "TransactWriteItems",
    "UpdateItem",
];
/// Operations that take no `ReturnConsumedCapacity`.
const UNMETERED: [&str; 3] = ["DescribeTable", "DescribeTimeToLive", "ListTables"];
/// The request fields a page cursor may set.
const CURSOR_FIELDS: [&str; 4] = [
    "ExclusiveStartKey",
    "ExclusiveStartTableName",
    "NextToken",
    "RequestItems",
];

/// Open the store behind `profile`. Nothing is sent yet.
pub fn open(
    profile: &ConnectionProfile,
    password: Option<&str>,
) -> Result<Box<dyn DocStore>, StoreError> {
    let target = Target::of(profile, password)?;
    let cloud = matches!(target.keys, Keys::Shared { .. } | Keys::Profile(_));
    Ok(Box::new(DynamoDb {
        http: Http::new(profile, target.origin, cloud)?,
        region: target.region,
        keys: target.keys,
    }))
}

/// The statement that reads the first page of a table, or of an index when
/// `parent` names its table.
pub fn browse_statement(parent: Option<&str>, name: &str) -> String {
    match parent {
        Some(table) => format!("Scan {}", json!({"TableName": table, "IndexName": name})),
        None => format!("Scan {}", json!({"TableName": name})),
    }
}

#[derive(Clone, Debug)]
enum Keys {
    /// Made up: an emulator checks nothing, and must not see a real key.
    Emulator {
        access_key_id: String,
    },
    Shared {
        access_key_id: String,
        secret_access_key: Secret,
    },
    Profile(Option<String>),
}

#[derive(Debug)]
struct Target {
    origin: Origin,
    region: String,
    keys: Keys,
}

impl Target {
    fn of(profile: &ConnectionProfile, password: Option<&str>) -> Result<Self, StoreError> {
        let named_region = match &profile.authentication {
            AuthenticationType::AwsRdsIam { region, .. } => Some(region.as_str()),
            _ => profile.database.as_deref(),
        }
        .map(str::trim)
        .filter(|region| !region.is_empty());
        if let Some(region) = named_region
            && !is_region(region)
        {
            return Err(StoreError::Failed(format!(
                "\"{region}\" is not an AWS region name"
            )));
        }
        let origin = if profile.server.trim().is_empty() {
            let region = named_region
                .ok_or_else(|| StoreError::Failed("choose an AWS region or an endpoint".into()))?;
            Origin::cloud(regional_host(region))
        } else {
            Origin::of(profile, LOCAL_PORT)?
        };
        if let Some(region) = endpoint_region(&origin.host) {
            return Ok(Self {
                keys: cloud_keys(profile, password)?,
                region: region.to_string(),
                origin: Origin::cloud(origin.host),
            });
        }
        if !is_local_host(&origin.host) {
            return Err(StoreError::NotAllowed(format!(
                "{} is not a DynamoDB endpoint or a local address, so SQLly sends it nothing",
                origin.host
            )));
        }
        Ok(Self {
            origin,
            region: named_region.unwrap_or("us-east-1").to_string(),
            keys: Keys::Emulator {
                access_key_id: emulator_key_id(profile.authentication.username()),
            },
        })
    }
}

fn cloud_keys(profile: &ConnectionProfile, password: Option<&str>) -> Result<Keys, StoreError> {
    match &profile.authentication {
        AuthenticationType::AwsRdsIam { profile, .. } => Ok(Keys::Profile(
            profile
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_string),
        )),
        AuthenticationType::SqlLogin { username, .. } if !username.trim().is_empty() => {
            Ok(Keys::Shared {
                access_key_id: username.trim().to_string(),
                secret_access_key: secret(password)
                    .ok_or_else(|| StoreError::SignIn("the secret access key is missing".into()))?,
            })
        }
        _ => Err(StoreError::SignIn(
            "sign in to DynamoDB with an AWS profile or an access key".into(),
        )),
    }
}

/// DynamoDB Local names its data file after the access key id, so the typed one
/// is kept, unless it looks like a real AWS key.
fn emulator_key_id(typed: Option<&str>) -> String {
    typed
        .map(str::trim)
        .filter(|id| {
            !id.is_empty() && id.len() < 16 && id.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .unwrap_or("local")
        .to_string()
}

fn is_region(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    parts.len() >= 3
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn regional_host(region: &str) -> String {
    let suffix = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    format!("dynamodb.{region}.{suffix}")
}

/// The region of a documented DynamoDB endpoint; `None` for any other host.
fn endpoint_region(host: &str) -> Option<&str> {
    let (rest, china) = match host.strip_suffix(".amazonaws.com.cn") {
        Some(rest) => (rest, true),
        None => (
            host.strip_suffix(".amazonaws.com")
                .or_else(|| host.strip_suffix(".api.aws"))?,
            false,
        ),
    };
    let labels: Vec<&str> = rest.split('.').collect();
    let region = match labels.as_slice() {
        ["dynamodb" | "dynamodb-fips", region] => region,
        [account, "ddb", region]
            if account.len() == 12 && account.bytes().all(|b| b.is_ascii_digit()) =>
        {
            region
        }
        [endpoint, "dynamodb", region, "vpce"] if endpoint.starts_with("vpce-") => region,
        _ => return None,
    };
    (is_region(region) && region.starts_with("cn-") == china).then_some(*region)
}

struct DynamoDb {
    http: Http,
    region: String,
    keys: Keys,
}

/// One request: the operation's name and body.
#[derive(Debug, PartialEq)]
struct Request {
    operation: String,
    body: Map<String, Value>,
}

/// The operation a statement asks for, before its effect is judged.
fn read_statement(statement: &str) -> Result<Operation, StoreError> {
    if let Some(operation) = parse_operation(statement) {
        return operation;
    }
    let text = statement.trim().trim_end_matches(';').trim_end();
    let mut body = Map::new();
    body.insert("Statement".into(), text.into());
    Ok(Operation {
        name: "ExecuteStatement".into(),
        body,
    })
}

fn effect_of(operation: &Operation) -> Effect {
    let reads = match operation.name.as_str() {
        "ExecuteStatement" => operation
            .body
            .get("Statement")
            .and_then(Value::as_str)
            .is_some_and(|text| {
                single_select(
                    Lexer::default(),
                    text,
                    &["INSERT", "UPDATE", "DELETE", "REMOVE", "SET"],
                )
                .is_some()
            }),
        name => READS.contains(&name),
    };
    if reads { Effect::Read } else { Effect::Write }
}

fn plan(
    statement: &str,
    page: Option<&str>,
    limit: usize,
    allow_writes: bool,
) -> Result<Request, StoreError> {
    let Operation { name, mut body } = {
        let operation = read_statement(statement)?;
        gate(effect_of(&operation), allow_writes)?;
        operation
    };
    let known = name == "ExecuteStatement"
        || READS.contains(&name.as_str())
        || WRITES.contains(&name.as_str());
    if !known {
        return Err(StoreError::NotAllowed(format!(
            "SQLly does not run the DynamoDB operation {name}"
        )));
    }
    let is_select = name == "ExecuteStatement"
        && effect_of(&Operation {
            name: name.clone(),
            body: body.clone(),
        }) == Effect::Read;
    if is_select || matches!(name.as_str(), "Query" | "Scan" | "ListTables") {
        let most = if name == "ListTables" { 100 } else { MAX_PAGE };
        let page_size = limit.clamp(1, most) as u64;
        let asked = body.get("Limit").and_then(Value::as_u64);
        body.insert(
            "Limit".into(),
            asked.map_or(page_size, |own| own.min(page_size)).into(),
        );
    }
    if !UNMETERED.contains(&name.as_str()) {
        body.entry("ReturnConsumedCapacity")
            .or_insert_with(|| "TOTAL".into());
    }
    for (field, value) in read_cursor(page)?.unwrap_or_default() {
        if !CURSOR_FIELDS.contains(&field.as_str()) {
            return Err(StoreError::Failed("the page cursor is not valid".into()));
        }
        body.insert(field, value);
    }
    Ok(Request {
        operation: name,
        body,
    })
}

/// A typed DynamoDB value as plain JSON. Binary and set values keep their
/// DynamoDB type name, since JSON has neither.
fn plain(value: &Value) -> Value {
    let Some((kind, inner)) = value
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.iter().next())
    else {
        return value.clone();
    };
    match (kind.as_str(), inner) {
        ("S" | "BOOL", inner) => inner.clone(),
        ("NULL", _) => Value::Null,
        ("N", Value::String(digits)) => number_value(digits),
        ("M", Value::Object(fields)) => plain_item(fields),
        ("L", Value::Array(items)) => items.iter().map(plain).collect(),
        ("NS", Value::Array(items)) => {
            let numbers: Vec<Value> = items
                .iter()
                .map(|item| item.as_str().map_or_else(|| item.clone(), number_value))
                .collect();
            json!({ "NS": numbers })
        }
        _ => value.clone(),
    }
}

fn plain_item(fields: &Map<String, Value>) -> Value {
    Value::Object(
        fields
            .iter()
            .map(|(name, value)| (name.clone(), plain(value)))
            .collect(),
    )
}

fn items(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .map(plain_item)
        .collect()
}

fn documents(operation: &str, reply: &Value) -> Vec<Value> {
    let one = |field: &str| {
        reply
            .get(field)
            .and_then(Value::as_object)
            .map(plain_item)
            .into_iter()
            .collect::<Vec<_>>()
    };
    let whole = |field: &str| reply.get(field).cloned().into_iter().collect::<Vec<_>>();
    match operation {
        // Only a count was asked for.
        "Query" | "Scan" if reply.get("Items").is_none() => vec![json!({
            "Count": reply.get("Count"),
            "ScannedCount": reply.get("ScannedCount"),
        })],
        "Query" | "Scan" | "ExecuteStatement" => items(reply.get("Items")),
        "GetItem" => one("Item"),
        "BatchGetItem" => reply
            .get("Responses")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|tables| tables.values())
            .flat_map(|found| items(Some(found)))
            .collect(),
        "TransactGetItems" => reply
            .get("Responses")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|found| found.get("Item").and_then(Value::as_object))
            .map(plain_item)
            .collect(),
        "DescribeTable" => whole("Table"),
        "DescribeTimeToLive" => whole("TimeToLiveDescription"),
        "ListTables" => reply
            .get("TableNames")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|name| json!({ "TableName": name }))
            .collect(),
        // Writes the service did not apply, which the caller must see.
        "BatchWriteItem" => reply
            .get("UnprocessedItems")
            .filter(|left| left.as_object().is_some_and(|tables| !tables.is_empty()))
            .map(|left| json!({ "UnprocessedItems": left }))
            .into_iter()
            .collect(),
        _ => one("Attributes"),
    }
}

fn next_cursor(operation: &str, reply: &Value) -> Option<String> {
    let (from, to) = match operation {
        "Query" | "Scan" => ("LastEvaluatedKey", "ExclusiveStartKey"),
        "ExecuteStatement" => ("NextToken", "NextToken"),
        "ListTables" => ("LastEvaluatedTableName", "ExclusiveStartTableName"),
        "BatchGetItem" => ("UnprocessedKeys", "RequestItems"),
        _ => return None,
    };
    let value = reply.get(from)?;
    let empty = match value {
        Value::Object(object) => object.is_empty(),
        Value::String(text) => text.is_empty(),
        _ => true,
    };
    (!empty).then(|| json!({ to: value }).to_string())
}

/// The capacity units of a reply: one entry, or one per table.
fn cost(reply: &Value) -> Option<(f64, String)> {
    let units = |entry: &Value| entry.get("CapacityUnits").and_then(Value::as_f64);
    let total = match reply.get("ConsumedCapacity")? {
        Value::Array(entries) => {
            let counted: Vec<f64> = entries.iter().filter_map(units).collect();
            (!counted.is_empty()).then(|| counted.iter().sum::<f64>())
        }
        entry => units(entry),
    }?;
    Some((total, COST_UNIT.to_string()))
}

fn read_reply(operation: &str, reply: &Reply) -> Result<Page, StoreError> {
    if !reply.ok() {
        return Err(service_error(reply.status, &reply.body));
    }
    let body = reply.json()?;
    Ok(Page {
        documents: documents(operation, &body),
        next: next_cursor(operation, &body),
        cost: cost(&body),
    })
}

fn service_error(status: u16, body: &str) -> StoreError {
    let parsed = parse_json(body).unwrap_or_default();
    let text = |name: &str| parsed.get(name).and_then(Value::as_str);
    let kind = text("__type")
        .map(|kind| kind.rsplit('#').next().unwrap_or(kind))
        .unwrap_or_default();
    if kind.is_empty() {
        return status_error(status, plain_message(status, body));
    }
    let message = match text("message").or_else(|| text("Message")) {
        Some(message) => format!("{kind}: {message}"),
        None => kind.to_string(),
    };
    match kind {
        "ResourceNotFoundException" => StoreError::NotFound(message),
        "ProvisionedThroughputExceededException"
        | "RequestLimitExceeded"
        | "ThrottlingException"
        | "Throttling" => StoreError::Throttled(message),
        "ExpiredTokenException"
        | "IncompleteSignatureException"
        | "InvalidSignatureException"
        | "MissingAuthenticationTokenException"
        | "UnrecognizedClientException" => StoreError::SignIn(message),
        _ if unclear(status) => StoreError::Unclear(message),
        _ => StoreError::Failed(message),
    }
}

impl DynamoDb {
    fn identity(&self) -> AwsIdentity<'_> {
        match &self.keys {
            Keys::Emulator { access_key_id } => AwsIdentity::Keys {
                access_key_id,
                secret_access_key: "local",
            },
            Keys::Shared {
                access_key_id,
                secret_access_key,
            } => AwsIdentity::Keys {
                access_key_id,
                secret_access_key: secret_access_key.reveal(),
            },
            Keys::Profile(name) => AwsIdentity::Profile(name.as_deref()),
        }
    }

    async fn send(
        &self,
        sign_in: &Arc<dyn CloudSignIn>,
        request: &Request,
    ) -> Result<Reply, StoreError> {
        let mut call = Call::new(Method::POST, Vec::<String>::new())
            .header("content-type", "application/x-amz-json-1.0")
            .header(
                "x-amz-target",
                format!("DynamoDB_20120810.{}", request.operation),
            );
        let body = Value::Object(request.body.clone()).to_string();
        let url = call.url(&self.http.dialed_origin().await?)?;
        let signed = {
            let headers: Vec<(&str, &str)> = call
                .headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            sign_in
                .sign_aws(
                    self.identity(),
                    AwsCall {
                        method: "POST",
                        url: url.as_str(),
                        headers: &headers,
                        body: body.as_bytes(),
                        service: "dynamodb",
                        region: &self.region,
                    },
                )
                .await?
        };
        call.headers.extend(signed);
        call.body = Some(body);
        self.http.send_to(url, call).await
    }

    async fn page(&self, request: &Request) -> Result<Page, StoreError> {
        let reply = self.send(&cloud::sign_in()?, request).await?;
        read_reply(&request.operation, &reply)
    }

    /// Table names are free to list, so this reads them all.
    async fn tables(&self) -> Result<Vec<Container>, StoreError> {
        let mut found = Vec::new();
        let mut seen = BTreeSet::new();
        let mut cursor: Option<String> = None;
        loop {
            let page = self
                .page(&plan("ListTables {}", cursor.as_deref(), 100, false)?)
                .await?;
            for table in &page.documents {
                if let Some(name) = table["TableName"].as_str() {
                    found.push(Container {
                        name: name.to_string(),
                        parent: None,
                        kind: "table".into(),
                    });
                }
            }
            match page.next {
                Some(next) if seen.insert(next.clone()) => cursor = Some(next),
                _ => return Ok(found),
            }
        }
    }
}

fn indexes(table: &str, description: &Value) -> Vec<Container> {
    ["GlobalSecondaryIndexes", "LocalSecondaryIndexes"]
        .iter()
        .filter_map(|field| description.get(field)?.as_array())
        .flatten()
        .filter_map(|index| index.get("IndexName")?.as_str())
        .map(|name| Container {
            name: name.to_string(),
            parent: Some(table.to_string()),
            kind: "index".into(),
        })
        .collect()
}

#[async_trait]
impl DocStore for DynamoDb {
    async fn containers(
        &self,
        parent: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Container>, StoreError> {
        until_cancelled(cancel, async {
            let Some(table) = parent else {
                return self.tables().await;
            };
            let request = plan(
                &format!("DescribeTable {}", json!({ "TableName": table })),
                None,
                1,
                false,
            )?;
            let page = self.page(&request).await?;
            Ok(page
                .documents
                .first()
                .map(|description| indexes(table, description))
                .unwrap_or_default())
        })
        .await
    }

    fn effect(&self, statement: &str) -> Effect {
        read_statement(statement).map_or(Effect::Write, |operation| effect_of(&operation))
    }

    /// DynamoDB has no databases, so `_database` changes nothing.
    async fn run(
        &self,
        _database: Option<&str>,
        statement: &str,
        page: Option<&str>,
        limit: usize,
        allow_writes: bool,
        cancel: &CancellationToken,
    ) -> Result<Page, StoreError> {
        let request = plan(statement, page, limit, allow_writes)?;
        until_cancelled(cancel, self.page(&request)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{exact_number, test_profile};
    use reqwest::header::HeaderMap;

    fn reply(status: u16, body: Value) -> Reply {
        Reply {
            status,
            headers: HeaderMap::new(),
            body: body.to_string(),
        }
    }

    #[test]
    fn only_documented_endpoints_are_aws() {
        for (host, region) in [
            ("dynamodb.us-east-1.amazonaws.com", "us-east-1"),
            ("dynamodb-fips.us-gov-west-1.api.aws", "us-gov-west-1"),
            ("123456789012.ddb.eu-west-1.amazonaws.com", "eu-west-1"),
            ("dynamodb.cn-north-1.amazonaws.com.cn", "cn-north-1"),
            (
                "vpce-1a2b-3c.dynamodb.us-east-1.vpce.amazonaws.com",
                "us-east-1",
            ),
        ] {
            assert_eq!(endpoint_region(host), Some(region), "{host}");
        }
        for host in [
            "dynamodb.us-east-1.amazonaws.com.evil.com",
            "evil.amazonaws.com",
            "s3.us-east-1.amazonaws.com",
            "dynamodb.us-east-1.amazonaws.com.cn",
            "evildynamodb.us-east-1.amazonaws.com",
            "localhost",
        ] {
            assert_eq!(endpoint_region(host), None, "{host}");
        }
    }

    #[test]
    fn a_real_key_never_reaches_an_emulator_or_an_unknown_host() {
        let local = test_profile("http://localhost:8000", "AKIAIOSFODNN7EXAMPLE");
        let target = Target::of(&local, Some("real-secret")).unwrap();
        match &target.keys {
            Keys::Emulator { access_key_id } => assert_eq!(access_key_id, "local"),
            other => panic!("{other:?}"),
        }
        let named = Target::of(&test_profile("localhost:8000", "myteam"), None).unwrap();
        assert!(
            matches!(named.keys, Keys::Emulator { access_key_id } if access_key_id == "myteam")
        );
        let mut signed_in = local.clone();
        signed_in.authentication = AuthenticationType::AwsRdsIam {
            username: String::new(),
            region: "eu-west-1".into(),
            profile: Some("prod".into()),
        };
        let target = Target::of(&signed_in, None).unwrap();
        assert!(matches!(target.keys, Keys::Emulator { .. }));
        assert_eq!(target.region, "eu-west-1");

        let stranger = test_profile("dynamodb.us-east-1.amazonaws.co", "AKIA");
        assert!(matches!(
            Target::of(&stranger, Some("s")),
            Err(StoreError::NotAllowed(_))
        ));
    }

    #[test]
    fn the_cloud_is_always_reached_over_https() {
        let profile = test_profile("http://dynamodb.us-east-1.amazonaws.com", "AKIA");
        let target = Target::of(&profile, Some("s")).unwrap();
        assert_eq!((target.origin.https, target.origin.port), (true, 443));
        let mut by_region = test_profile("", "AKIA");
        by_region.database = Some("eu-west-1".into());
        let target = Target::of(&by_region, Some("s")).unwrap();
        assert_eq!(target.origin.host, "dynamodb.eu-west-1.amazonaws.com");
        by_region.database = Some("eu-west-1.evil.com/".into());
        assert!(Target::of(&by_region, Some("s")).is_err());
    }

    #[test]
    fn anything_not_proven_to_read_is_a_write() {
        let effect = |text: &str| {
            read_statement(text).map_or(Effect::Write, |operation| effect_of(&operation))
        };
        for read in [
            "SELECT * FROM \"Music\" WHERE \"Artist\"='DELETE'",
            "select a from b;",
            "Scan {\"TableName\":\"Music\"}",
            "ExecuteStatement {\"Statement\":\"SELECT * FROM m WHERE a=?\",\"Parameters\":[{\"S\":\"x\"}]}",
        ] {
            assert_eq!(effect(read), Effect::Read, "{read}");
        }
        for write in [
            "",
            "DELETE FROM \"Music\" WHERE \"Artist\"='a'",
            "INSERT INTO \"Music\" VALUE {'Artist':'a'}",
            "UPDATE \"Music\" SET a=1 WHERE b=2",
            "SELECT 1; DELETE FROM m",
            "/* SELECT */ DELETE FROM m",
            "ExecuteStatement {\"Statement\":\"DELETE FROM m\"}",
            "ExecuteStatement {}",
            "DeleteTable {\"TableName\":\"Music\"}",
            "scan {\"TableName\":\"Music\"}",
            "Scan {\"TableName\":",
        ] {
            assert_eq!(effect(write), Effect::Write, "{write}");
        }
        assert!(matches!(
            plan("PutItem {}", None, 10, false),
            Err(StoreError::NotAllowed(_))
        ));
        assert!(plan("PutItem {}", None, 10, true).is_ok());
        assert!(matches!(
            plan("DeleteTable {\"TableName\":\"a\"}", None, 10, true),
            Err(StoreError::NotAllowed(_))
        ));
    }

    #[test]
    fn every_read_is_bounded_and_asks_for_its_cost() {
        let scan = plan("Scan {\"TableName\":\"Thread\"}", None, 50, false).unwrap();
        assert_eq!(scan.body["Limit"], 50);
        assert_eq!(scan.body["ReturnConsumedCapacity"], "TOTAL");
        let select = plan("SELECT * FROM \"Thread\"", None, 50, false).unwrap();
        assert_eq!(select.operation, "ExecuteStatement");
        assert_eq!(select.body["Limit"], 50);
        let small = plan("Scan {\"TableName\":\"T\",\"Limit\":5}", None, 50, false).unwrap();
        assert_eq!(small.body["Limit"], 5);
        let write = plan("DELETE FROM t WHERE a=1", None, 50, true).unwrap();
        assert!(!write.body.contains_key("Limit"));
        assert!(plan("Scan {}", Some("{\"TableName\":\"Other\"}"), 5, false).is_err());
    }

    /// The reply in the Scan reference's examples, with a key and a long
    /// number added.
    #[test]
    fn a_page_keeps_digits_cost_and_the_services_cursor() {
        let body = json!({
            "ConsumedCapacity": {"CapacityUnits": 0.5, "TableName": "Reply"},
            "Count": 1, "ScannedCount": 4,
            "Items": [{
                "PostedBy": {"S": "User A"},
                "Big": {"N": "12345678901234567890.123456789"},
                "Small": {"N": "42"},
                "Tags": {"SS": ["a", "b"]},
                "Scores": {"NS": ["1", "2.5"]},
                "Raw": {"B": "aGk="},
                "Deep": {"M": {"L": {"L": [{"BOOL": true}, {"NULL": true}]}}}
            }],
            "LastEvaluatedKey": {"Id": {"N": "9007199254740993"}}
        });
        let page = read_reply("Scan", &reply(200, body)).unwrap();
        let item = &page.documents[0];
        assert_eq!(
            exact_number(&item["Big"]),
            Some("12345678901234567890.123456789")
        );
        assert_eq!(item["Small"], 42);
        assert_eq!(item["Tags"], json!({"SS": ["a", "b"]}));
        assert_eq!(item["Scores"], json!({"NS": [1, 2.5]}));
        assert_eq!(item["Deep"]["L"], json!([true, null]));
        assert_eq!(page.cost, Some((0.5, "capacity units".into())));
        let next = plan(
            "Scan {\"TableName\":\"Reply\"}",
            page.next.as_deref(),
            5,
            false,
        )
        .unwrap();
        assert_eq!(
            next.body["ExclusiveStartKey"],
            json!({"Id": {"N": "9007199254740993"}})
        );
    }

    #[test]
    fn an_empty_page_may_still_have_a_next_one() {
        let body = json!({"Items": [], "LastEvaluatedKey": {"Id": {"S": "a"}}});
        let page = read_reply("Scan", &reply(200, body)).unwrap();
        assert!(page.documents.is_empty() && page.next.is_some() && page.cost.is_none());
        let body = json!({"Items": [], "NextToken": "abc"});
        let page = read_reply("ExecuteStatement", &reply(200, body)).unwrap();
        assert_eq!(page.next.as_deref(), Some("{\"NextToken\":\"abc\"}"));
    }

    #[test]
    fn unfinished_batches_are_not_hidden() {
        let body = json!({
            "Responses": {"T": [{"a": {"S": "x"}}]},
            "UnprocessedKeys": {"T": {"Keys": [{"a": {"S": "y"}}]}},
            "ConsumedCapacity": [{"CapacityUnits": 1.0}, {"CapacityUnits": 2.0}]
        });
        let page = read_reply("BatchGetItem", &reply(200, body)).unwrap();
        assert!(page.next.unwrap().contains("RequestItems"));
        assert_eq!(page.cost.unwrap().0, 3.0);
        let body = json!({"UnprocessedItems": {"T": [{}]}});
        let page = read_reply("BatchWriteItem", &reply(200, body)).unwrap();
        assert_eq!(page.documents.len(), 1);
    }

    #[test]
    fn errors_keep_their_meaning() {
        let error = |kind: &str| {
            service_error(
                400,
                &json!({"__type": format!("com.amazonaws.dynamodb.v20120810#{kind}"), "message": "m"})
                    .to_string(),
            )
        };
        assert!(matches!(
            error("ResourceNotFoundException"),
            StoreError::NotFound(_)
        ));
        assert!(matches!(
            error("ProvisionedThroughputExceededException"),
            StoreError::Throttled(_)
        ));
        assert!(matches!(
            error("UnrecognizedClientException"),
            StoreError::SignIn(_)
        ));
        assert!(matches!(
            error("ValidationException"),
            StoreError::Failed(_)
        ));
        assert!(matches!(
            service_error(502, "<html>"),
            StoreError::Unclear(_)
        ));
        let failed = service_error(500, r#"{"__type":"x#InternalServerError"}"#);
        assert!(matches!(failed, StoreError::Unclear(_)), "{failed:?}");
    }
}
