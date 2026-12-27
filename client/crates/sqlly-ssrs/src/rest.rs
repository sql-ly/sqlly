//! REST API v2.0 of the web portal (2017 and later). Used for the items SOAP
//! does not know: Power BI reports, Excel workbooks and KPIs.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::{Bytes, BytesMut};
use hyper::{Method, StatusCode};
use serde_json::{Map, Value, json};
use url::Url;

use crate::error::{Result, SsrsError};
use crate::http::{Request, Response, Transport, redirect_target};
use crate::model::{CatalogItem, ItemKind};
use crate::paths::sha256_hex;
use crate::say;
use crate::soap::{read_date, server_error};

/// Above this the item API is not meant to be used and the upload one is.
const LARGE_FILE: usize = 25 * 1024 * 1024;

#[derive(Debug)]
pub struct RestClient {
    transport: Arc<Transport>,
    base: String,
}

impl RestClient {
    /// `portal` is the web portal address, such as `https://host/Reports`.
    pub fn new(transport: Arc<Transport>, portal: &Url) -> Self {
        Self {
            transport,
            base: format!("{}/api/v2.0", portal.as_str().trim_end_matches('/')),
        }
    }

    fn url(&self, rest: &str) -> Result<Url> {
        Url::parse(&format!("{}/{rest}", self.base))
            .map_err(|e| SsrsError::Invalid(e.to_string().into()))
    }

    async fn get(&self, rest: &str, path: &str) -> Result<Response> {
        let request =
            Request::new(Method::GET, self.url(rest)?).header("accept", "application/json");
        check(self.transport.send(request).await?, path)
    }

    async fn get_json(&self, rest: &str, path: &str) -> Result<Value> {
        let response = self.get(rest, path).await?;
        serde_json::from_slice(&response.body)
            .map_err(|_| SsrsError::Protocol("the web portal did not answer with JSON".into()))
    }

    /// The portal refuses writes without the token it set as a cookie.
    async fn write(
        &self,
        method: Method,
        rest: &str,
        path: &str,
        content_type: &str,
        body: Bytes,
    ) -> Result<Response> {
        if self.transport.cookie("XSRF-TOKEN").is_none() {
            self.get("Me", path).await?;
        }
        let mut request = Request::new(method, self.url(rest)?)
            .header("accept", "application/json")
            .body(content_type, body)
            .transfer();
        if let Some(token) = self.transport.cookie("XSRF-TOKEN") {
            request = request.header("x-xsrf-token", percent_decode(&token));
        }
        check(self.transport.send(request).await?, path)
    }

    /// Checks that the API is there.
    pub async fn probe(&self) -> Result<()> {
        self.get_json("System", "/").await.map(|_| ())
    }

    /// Items only this API knows.
    pub async fn list(&self) -> Result<Vec<CatalogItem>> {
        let answer = self.get_json("CatalogItems", "/").await?;
        let rows = answer
            .get("value")
            .and_then(Value::as_array)
            .ok_or_else(|| SsrsError::Protocol("the item list has no items".into()))?;
        if answer.get("@odata.nextLink").is_some() {
            return Err(SsrsError::Unsupported(say!(
                "errors.portal_pages",
                "the web portal lists items in pages, which SQLly does not read yet"
            )));
        }
        Ok(rows
            .iter()
            .filter_map(read_item)
            .filter(|i| i.kind.is_rest_only() || i.kind == ItemKind::MobileReport)
            .collect())
    }

    pub async fn find(&self, path: &str) -> Result<Option<CatalogItem>> {
        match self.get_json(&by_path("CatalogItems", path), path).await {
            Ok(value) => Ok(read_item(&value)),
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub async fn definition(&self, item: &CatalogItem) -> Result<Bytes> {
        if item.kind == ItemKind::Kpi {
            let kpi = self
                .get_json(&by_path("Kpis", &item.path), &item.path)
                .await?;
            return serde_json::to_vec_pretty(&portable_kpi(kpi))
                .map(Bytes::from)
                .map_err(|e| SsrsError::Protocol(e.to_string()));
        }
        let set = entity_set(item.kind)?;
        let request = Request::new(
            Method::GET,
            self.url(&format!("{}/Content/$value", by_path(set, &item.path)))?,
        )
        .transfer();
        Ok(check(self.transport.send(request).await?, &item.path)?.body)
    }

    pub async fn write_definition(
        &self,
        item: &CatalogItem,
        content: Bytes,
        overwrite: bool,
    ) -> Result<()> {
        let existing = self.find(&item.path).await?;
        if existing.is_some() && !overwrite {
            return Err(SsrsError::AlreadyExists {
                path: item.path.clone(),
            });
        }
        let set = entity_set(item.kind)?;
        // Read again after an update: some portals answer an update with
        // success and keep the old file.
        let before = match existing {
            Some(_) => Some(sha256_hex(&self.definition(item).await?)),
            None => None,
        };
        let mut payload = if item.kind == ItemKind::Kpi {
            match serde_json::from_slice(&content) {
                Ok(Value::Object(map)) => map,
                _ => {
                    return Err(SsrsError::Invalid(say!(
                        "errors.not_a_kpi",
                        "{path} is not a KPI file",
                        path = item.path.as_str()
                    )));
                }
            }
        } else {
            Map::new()
        };
        payload.insert(
            "@odata.type".into(),
            json!(format!("#Model.{}", item.kind.wire_name())),
        );
        payload.insert("Name".into(), json!(item.name()));
        payload.insert("Path".into(), json!(item.path));
        payload.insert(
            "Description".into(),
            json!(item.description.as_deref().unwrap_or("")),
        );
        payload.insert("Hidden".into(), json!(item.hidden));
        let large = item.kind != ItemKind::Kpi && content.len() > LARGE_FILE;
        if large {
            let boundary = format!("sqlly-{}", uuid::Uuid::new_v4().simple());
            let mut body = BytesMut::with_capacity(content.len() + 512);
            body.extend_from_slice(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"File\"; filename=\"{}\"\r\nContent-Type: application/octet-stream\r\n\r\n",
                    item.name().replace(['"', '\r', '\n'], "_")
                )
                .as_bytes(),
            );
            body.extend_from_slice(&content);
            body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
            self.write(
                Method::POST,
                &format!("{}/Model.Upload", by_path(set, &item.path)),
                &item.path,
                &format!("multipart/form-data; boundary={boundary}"),
                body.freeze(),
            )
            .await?;
        } else if item.kind != ItemKind::Kpi {
            payload.insert("Content".into(), json!(BASE64.encode(&content)));
            payload.insert("ContentType".into(), json!(""));
        }
        // The upload carries no description, so it is set afterwards.
        let half = |e: SsrsError| SsrsError::HalfWritten(Box::new(e));
        let id = match (&existing, large) {
            (Some(existing), _) => Some(existing.id.clone()),
            (None, true) => self.find(&item.path).await.map_err(half)?.map(|i| i.id),
            (None, false) => None,
        };
        let body = Bytes::from(Value::Object(payload).to_string());
        let send = |method, address: String| {
            let body = body.clone();
            async move {
                self.write(method, &address, &item.path, "application/json", body)
                    .await
            }
        };
        let Some(id) = id else {
            send(Method::POST, "CatalogItems".into()).await?;
            return Ok(());
        };
        // The documentation of version 2.0 has PATCH for this. Microsoft's own
        // script uses PUT, so that is tried when PATCH changed nothing.
        let address = format!("CatalogItems({id})");
        let sent = send(Method::PATCH, address.clone()).await;
        sent.map_err(|e| if large { half(e) } else { e })?;
        let Some(before) = before else {
            return Ok(());
        };
        let look = async || {
            let content_now = self.definition(item).await?;
            let there = if holds(item.kind, &content_now, &content) {
                There::Sent
            } else if sha256_hex(&content_now) == before {
                There::Old
            } else {
                There::Other
            };
            let now = self.find(&item.path).await?;
            let details = now.is_some_and(|now| {
                let text = |i: &CatalogItem| {
                    let text = i.description.as_deref().unwrap_or_default();
                    text.replace("\r\n", "\n").trim().to_owned()
                };
                now.hidden == item.hidden && text(&now) == text(item)
            });
            Ok::<_, SsrsError>((there, details))
        };
        let mut found = look().await.map_err(half)?;
        if matches!(found, (There::Old, _) | (There::Sent, false)) {
            send(Method::PUT, address).await.map_err(half)?;
            found = look().await.map_err(half)?;
        }
        match found {
            (There::Sent, true) => Ok(()),
            (There::Old, _) => Err(half(SsrsError::Unsupported(say!(
                "errors.portal_kept_old",
                "the web portal accepted the new version and still has the old one"
            )))),
            _ => Err(half(SsrsError::Unsupported(say!(
                "errors.portal_differs",
                "the web portal accepted the new version, but what it has now is not what was sent. Check it there"
            )))),
        }
    }
}

/// What the portal has after an update.
enum There {
    Sent,
    Old,
    Other,
}

/// Whether what the portal has is what was sent. A KPI comes back with more
/// fields than it was given.
fn holds(kind: ItemKind, there: &[u8], sent: &[u8]) -> bool {
    if kind != ItemKind::Kpi {
        return there == sent;
    }
    let read = |bytes| serde_json::from_slice::<Map<String, Value>>(bytes).unwrap_or_default();
    let there = read(there);
    read(sent)
        .iter()
        .filter(|(name, value)| !name.starts_with('@') && !value.is_null())
        .all(|(name, value)| there.get(name) == Some(value))
}

fn entity_set(kind: ItemKind) -> Result<&'static str> {
    match kind {
        ItemKind::PowerBiReport => Ok("PowerBIReports"),
        ItemKind::ExcelWorkbook => Ok("ExcelWorkbooks"),
        ItemKind::Kpi => Ok("Kpis"),
        other => Err(SsrsError::Unsupported(say!(
            "errors.not_through_portal",
            "items of this kind are not read through the web portal: {kind}",
            kind = other
        ))),
    }
}

/// `Set(Path='/a''b')`, percent-encoded.
fn by_path(set: &str, path: &str) -> String {
    let mut encoded = String::new();
    for byte in path.replace('\'', "''").bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'\'') {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    format!("{set}(Path='{encoded}')")
}

fn percent_decode(text: &str) -> String {
    // `+` stays: the token is not form data.
    url::form_urlencoded::parse(format!("v={}", text.replace('+', "%2B")).as_bytes())
        .next()
        .map(|(_, v)| v.into_owned())
        .unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn read_item(value: &Value) -> Option<CatalogItem> {
    let text = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
    let type_name = text("Type")?;
    Some(CatalogItem {
        id: text("Id").unwrap_or_default(),
        path: text("Path").filter(|p| p.starts_with('/') && p.len() > 1)?,
        kind: ItemKind::from_rest(&type_name),
        type_name,
        description: text("Description").filter(|d| !d.is_empty()),
        hidden: value
            .get("Hidden")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        size: value.get("Size").and_then(Value::as_u64),
        modified: text("ModifiedDate").and_then(|d| read_date(&d)),
        modified_by: text("ModifiedBy"),
        mime_type: None,
    })
}

/// A KPI without what belongs to the server it came from.
fn portable_kpi(mut kpi: Value) -> Value {
    if let Some(map) = kpi.as_object_mut() {
        map.retain(|name, _| {
            !name.starts_with("@odata.context")
                && !matches!(
                    name.as_str(),
                    "Id" | "Path"
                        | "ParentFolderId"
                        | "CreatedBy"
                        | "CreatedDate"
                        | "ModifiedBy"
                        | "ModifiedDate"
                        | "IsFavorite"
                        | "Size"
                        | "Content"
                        | "ContentType"
                        | "Roles"
                )
        });
    }
    kpi
}

fn check(response: Response, path: &str) -> Result<Response> {
    if let Some(target) = redirect_target(&response) {
        return Err(SsrsError::Protocol(format!(
            "the web portal redirects to {target}"
        )));
    }
    if response.status.is_success() {
        return Ok(response);
    }
    let body: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    let error = body.get("error").unwrap_or(&body);
    let field = |lower: &str, upper: &str| {
        error
            .get(lower)
            .or_else(|| error.get(upper))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let code = field("code", "Code");
    let message = Some(field("message", "Message"))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| format!("the web portal answered {}", response.status));
    Err(match response.status {
        StatusCode::NOT_FOUND => SsrsError::NotFound { path: path.into() },
        StatusCode::CONFLICT => SsrsError::AlreadyExists { path: path.into() },
        StatusCode::FORBIDDEN => SsrsError::Forbidden(message.into()),
        _ => server_error(&code, message, path),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_quoted_and_encoded() {
        assert_eq!(
            by_path("Kpis", "/Bob's KPIs/50% & up"),
            "Kpis(Path='%2FBob''s%20KPIs%2F50%25%20%26%20up')"
        );
    }

    #[test]
    fn tokens_are_decoded_once() {
        assert_eq!(percent_decode("a%2Bb%2F%3D+c"), "a+b/=+c");
        assert_eq!(percent_decode("a%0D%0Ab"), "ab");
    }

    #[test]
    fn kpis_lose_server_fields_only() {
        let kpi = portable_kpi(
            json!({"Id":"1","Path":"/k","ModifiedBy":"x","Values":{"Value":{"Id":"d"}}}),
        );
        assert_eq!(kpi, json!({"Values":{"Value":{"Id":"d"}}}));
    }
}
