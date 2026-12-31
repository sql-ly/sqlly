//! # Semantic model driver: Power BI, Fabric and Analysis Services
//!
//! Two published ways in, chosen by the address
//! ([`sqlly_core::SemanticModelEndpoint`]):
//!
//! * **Power BI and Fabric** over the Power BI REST API with a Microsoft
//!   Entra token. Queries go to `executeDaxQueries`, which answers in Arrow
//!   and needs a model on a capacity; where that is refused, to
//!   `executeQueries`, which answers in JSON with documented size limits.
//! * **SQL Server Analysis Services** over HTTP (`msmdpump.dll`) with XML for
//!   Analysis ([MS-SSAS]), signing in with a user name and password or
//!   anonymously.
//!
//! Both are read-only here. The connection policy accepts queries only, and
//! the driver sends one query per request, so nothing can ride along behind
//! an accepted one.
//!
//! The parsers are tested against responses built from the published
//! documentation; neither has been run against a live service.

#![forbid(unsafe_code)]

mod catalog;
mod rest;
mod sink;
mod xmla;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use futures::{StreamExt, TryStreamExt};
use serde_json::{Value, json};
use sqlly_core::{
    AuthenticationType, ConnectionProfile, DatabaseSummary, DisplayMessage, EventBus, EventPayload,
    MaterializedResultSet, PowerBiWorkspace, RowSender, SemanticModelEndpoint,
    SemanticModelSettings, ServerStatistics, SessionId, StudioError, StudioResult,
};
use sqlly_intel::semantic_model::CatalogRequest;
use tokio_util::sync::CancellationToken;

use crate::driver::{QueryStreamer, SqlTransport};
use sink::Sink;
use xmla::Session;

const POWER_BI_BASE: &str = "https://api.powerbi.com/v1.0/myorg";

/// Largest reply held in memory: one REST answer, or one error page.
const MAX_BODY_BYTES: usize = 256 * 1024 * 1024;
const MAX_ERROR_BYTES: usize = 1024 * 1024;

/// How long a metadata read may take when the profile sets no limit.
const DEFAULT_COLLECT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);

/// Environment variables a profile without a sign-in of its own falls back
/// to, for one-shot CLI runs.
pub const TOKEN_ENV_VARIABLES: [&str; 2] = ["SQLLY_POWERBI_TOKEN", "SQLLY_ENTRA_ACCESS_TOKEN"];

struct PowerBi {
    base: String,
    token: String,
    workspace: PowerBiWorkspace,
    /// The model as the profile or the address names it.
    model: Option<ModelName>,
    resolved: tokio::sync::OnceCell<String>,
    /// Set once this model answered in JSON after refusing Arrow.
    json_only: AtomicBool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ModelName {
    Id(String),
    Name(String),
}

struct Xmla {
    url: String,
    host: String,
    /// `None` signs in anonymously.
    login: Option<(String, String)>,
    catalog: Option<String>,
}

enum Service {
    PowerBi(PowerBi),
    Xmla(Xmla),
}

/// What is running, for Cancel.
#[derive(Clone)]
struct Running {
    session_id: SessionId,
    /// The Analysis Services session to cancel.
    server_session: Option<String>,
}

/// An open connection. Nothing is held on the wire between requests.
pub struct SemanticModelClient {
    http: reqwest::Client,
    service: Service,
    settings: SemanticModelSettings,
    timeout: Option<Duration>,
    running: Arc<parking_lot::Mutex<Option<Running>>>,
    cancel: CancellationToken,
}

/// The name of the environment variable that signs this profile in, when it
/// carries no sign-in of its own. Never returns the token.
pub fn token_env_fallback(profile: &ConnectionProfile) -> Option<String> {
    // Only Power BI takes a token; an anonymous server is just anonymous.
    borrows_env_token(profile)
        .then(|| env_token(|name| std::env::var(name).ok()))
        .flatten()
        .map(|(name, _)| name.to_string())
}

/// Whether opening `profile` here would sign in to Power BI with a token
/// from this process's environment, because the profile brings none.
pub fn borrows_env_token(profile: &ConnectionProfile) -> bool {
    sqlly_core::semantic_model_token_scope(&profile.server).is_some()
        && crate::kusto::defers_to_env(profile)
}

fn env_token(lookup: impl Fn(&str) -> Option<String>) -> Option<(&'static str, String)> {
    TOKEN_ENV_VARIABLES.into_iter().find_map(|name| {
        lookup(name)
            .filter(|t| !t.trim().is_empty())
            .map(|t| (name, t))
    })
}

fn power_bi_token(profile: &ConnectionProfile) -> StudioResult<String> {
    let token = if crate::kusto::defers_to_env(profile) {
        env_token(|name| std::env::var(name).ok()).map(|(_, token)| token)
    } else {
        match &profile.authentication {
            AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode => {
                profile.runtime_entra_access_token.clone()
            }
            AuthenticationType::AuthToken { secret_ref } => Some(secret_ref.resolve()?),
            _ => {
                return Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
                    "services.errors.semantic_model_entra_required",
                    "Power BI and Fabric connections sign in with a Microsoft Entra account",
                )));
            }
        }
    };
    token
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            StudioError::AuthenticationMessage(DisplayMessage::new(
                "services.errors.semantic_model_no_sign_in",
                "Not signed in to Power BI: choose a Microsoft Entra account for this connection and connect again",
            ))
        })
}

fn xmla_login(profile: &ConnectionProfile) -> StudioResult<Option<(String, String)>> {
    match &profile.authentication {
        AuthenticationType::SqlLogin { username, .. } if username.trim().is_empty() => Ok(None),
        AuthenticationType::SqlLogin {
            username,
            secret_ref,
        } => Ok(Some((username.trim().to_string(), secret_ref.resolve()?))),
        _ => Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
            "services.errors.semantic_model_password_required",
            "Analysis Services over HTTP signs in with a user name and password, or anonymously when both are blank",
        ))),
    }
}

/// Refuses a profile with a tunnel or a proxy. Requests go to the model's own
/// address, so the way the user set would be left out without a word.
fn refuse_hops(profile: &ConnectionProfile) -> StudioResult<()> {
    let hops = crate::ssh::hops_for(profile)?;
    if hops.ssh.is_some() || hops.kube.is_some() || hops.ssm.is_some() || hops.proxy.is_some() {
        return Err(StudioError::InvalidProfileMessage(DisplayMessage::new(
            "services.errors.semantic_model_tunnel",
            "Semantic models can't be reached through a tunnel or a proxy, and this connection has one. SQLLY did not connect. Create the connection again without it.",
        )));
    }
    Ok(())
}

/// Open a connection: read the address, resolve the sign-in. Nothing is sent
/// until the first request.
pub async fn open_client(profile: &ConnectionProfile) -> StudioResult<SemanticModelClient> {
    refuse_hops(profile)?;
    let endpoint = SemanticModelEndpoint::parse(&profile.server)
        .map_err(|e| StudioError::InvalidProfile(e.to_string()))?;
    let chosen = profile
        .database
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .or(endpoint.catalog())
        .map(str::to_string);
    let (service, address, loopback) = match endpoint {
        SemanticModelEndpoint::PowerBi {
            workspace,
            model_id,
            ..
        } => {
            let model = match (chosen, model_id) {
                (Some(name), _) if sqlly_core::is_guid(&name) => Some(ModelName::Id(name)),
                (Some(name), _) => Some(ModelName::Name(name)),
                (None, id) => id.map(ModelName::Id),
            };
            let service = PowerBi {
                base: POWER_BI_BASE.to_string(),
                token: power_bi_token(profile)?,
                workspace,
                model,
                resolved: tokio::sync::OnceCell::new(),
                json_only: AtomicBool::new(false),
            };
            (Service::PowerBi(service), POWER_BI_BASE.to_string(), false)
        }
        SemanticModelEndpoint::Xmla { url, host, .. } => {
            let loopback = matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]" | "::1");
            let service = Xmla {
                url: url.clone(),
                host,
                login: xmla_login(profile)?,
                catalog: chosen,
            };
            (Service::Xmla(service), url, loopback)
        }
    };
    Ok(SemanticModelClient {
        http: crate::kusto::shared_http_client(profile, &address, loopback, None)?,
        service,
        settings: profile.semantic_model.clone().unwrap_or_default(),
        timeout: profile.statement_timeout(),
        running: Arc::new(parking_lot::Mutex::new(None)),
        cancel: CancellationToken::new(),
    })
}

fn no_model_error() -> StudioError {
    StudioError::InvalidProfileMessage(DisplayMessage::new(
        "services.errors.semantic_model_required",
        "Choose a model first: pick one in the database list, or enter its name in the connection",
    ))
}

fn too_large() -> StudioError {
    StudioError::QueryExecution(format!(
        "the reply is larger than SQLLY reads in one piece ({} MB). Filter or aggregate the query and run it again",
        MAX_BODY_BYTES / (1024 * 1024)
    ))
}

/// The body, whole, up to `limit` bytes.
async fn read_capped(response: reqwest::Response, limit: usize) -> StudioResult<Vec<u8>> {
    let mut stream = std::pin::pin!(response.bytes_stream());
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            StudioError::QueryExecution(format!("the server's reply ended early: {e}"))
        })?;
        if body.len() + chunk.len() > limit {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl PowerBi {
    /// The path of the workspace: none for My workspace.
    async fn group(&self, http: &reqwest::Client) -> StudioResult<String> {
        match &self.workspace {
            PowerBiWorkspace::Mine => Ok(String::new()),
            PowerBiWorkspace::Id(id) => Ok(format!("/groups/{id}")),
            PowerBiWorkspace::Name(name) => {
                let filter = format!("name eq '{}'", name.replace('\'', "''"));
                let found = self
                    .get(http, "/groups", &[("$filter", filter.as_str())])
                    .await?;
                found["value"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|g| {
                        g["name"]
                            .as_str()
                            .is_some_and(|n| n.to_lowercase() == name.to_lowercase())
                    })
                    .and_then(|g| g["id"].as_str())
                    .filter(|id| sqlly_core::is_guid(id))
                    .map(|id| format!("/groups/{id}"))
                    .ok_or_else(|| {
                        StudioError::ConnectionMessage(
                            DisplayMessage::new(
                                "services.errors.semantic_model_workspace_missing",
                                format!(
                                    "Signed in to Power BI, but your account has no workspace named '{name}'"
                                ),
                            )
                            .with_arg("workspace", name),
                        )
                    })
            }
        }
    }

    async fn get(
        &self,
        http: &reqwest::Client,
        path: &str,
        query: &[(&str, &str)],
    ) -> StudioResult<Value> {
        let response = http
            .get(format!("{}{path}", self.base))
            .query(query)
            .bearer_auth(&self.token)
            .send()
            .await
            .map_err(|e| StudioError::Connection(format!("cannot reach Power BI: {e}")))?;
        let response = checked(response).await?;
        let body = read_capped(response, MAX_BODY_BYTES).await?;
        serde_json::from_slice(&body).map_err(|e| {
            StudioError::QueryExecution(format!("Power BI's reply could not be read: {e}"))
        })
    }

    /// `(id, name)` of the workspace's models, by name.
    async fn models(&self, http: &reqwest::Client) -> StudioResult<Vec<(String, String)>> {
        let group = self.group(http).await?;
        let found = self.get(http, &format!("{group}/datasets"), &[]).await?;
        let mut models: Vec<(String, String)> = found["value"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| {
                let id = m["id"].as_str().filter(|id| sqlly_core::is_guid(id))?;
                Some((id.to_string(), m["name"].as_str()?.to_string()))
            })
            .collect();
        models.sort_by_key(|(_, name)| name.to_lowercase());
        Ok(models)
    }

    /// The path of the model queries go to.
    async fn model_path(&self, http: &reqwest::Client) -> StudioResult<&str> {
        self.resolved
            .get_or_try_init(|| async {
                match self.model.as_ref().ok_or_else(no_model_error)? {
                    ModelName::Id(id) => {
                        Ok(format!("{}/datasets/{id}", self.group(http).await?))
                    }
                    ModelName::Name(name) => {
                        let models = self.models(http).await?;
                        let matching: Vec<_> = models
                            .iter()
                            .filter(|(_, n)| n.to_lowercase() == name.to_lowercase())
                            .collect();
                        match matching[..] {
                            [(id, _)] => {
                                Ok(format!("{}/datasets/{id}", self.group(http).await?))
                            }
                            [] => Err(model_missing(name)),
                            // Power BI allows two models of one name; picking
                            // either would be a guess.
                            _ => Err(StudioError::ConnectionMessage(
                                DisplayMessage::new(
                                    "services.errors.semantic_model_ambiguous",
                                    format!(
                                        "The workspace has {} models named '{name}'. Paste the address of the one you want from the browser",
                                        matching.len()
                                    ),
                                )
                                .with_arg("count", matching.len().to_string())
                                .with_arg("model", name),
                            )),
                        }
                    }
                }
            })
            .await
            .map(String::as_str)
    }
}

fn model_missing(name: &str) -> StudioError {
    StudioError::ConnectionMessage(
        DisplayMessage::new(
            "services.errors.semantic_model_missing",
            format!("Connected, but there is no model named '{name}' here"),
        )
        .with_arg("model", name),
    )
}

/// `response`, or the REST API's reason for refusing.
async fn checked(response: reqwest::Response) -> StudioResult<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let retry_after = response
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let body = read_capped(response, MAX_ERROR_BYTES)
        .await
        .unwrap_or_default();
    let detail = serde_json::from_slice(&body)
        .ok()
        .and_then(|v: Value| rest::json_error(&v))
        .unwrap_or_default();
    let said = |lead: &str| {
        if detail.is_empty() {
            lead.to_string()
        } else {
            format!("{lead}: {detail}")
        }
    };
    Err(match status.as_u16() {
        401 => StudioError::Authentication(said("Power BI refused the sign-in (HTTP 401)")),
        403 => StudioError::PermissionDenied(said(
            "Power BI refused the request. Querying a model needs Read and Build permission on it",
        )),
        404 => StudioError::ObjectNotFound(said("Power BI has no such workspace or model")),
        429 => StudioError::QueryExecution(match retry_after {
            Some(seconds) => format!(
                "Power BI is limiting how many queries your account may run. Try again in {seconds} seconds"
            ),
            None => {
                "Power BI is limiting how many queries your account may run. Try again in a minute"
                    .to_string()
            }
        }),
        _ if !detail.is_empty() => StudioError::QueryExecution(detail),
        code => StudioError::QueryExecution(format!("Power BI answered HTTP {code}")),
    })
}

/// What one query cost, as far as the client can tell.
#[derive(Default)]
struct Outcome {
    rows: u64,
    result_sets: usize,
    request_id: Option<String>,
}

impl SemanticModelClient {
    fn names_a_model(&self) -> bool {
        match &self.service {
            Service::PowerBi(service) => service.model.is_some(),
            Service::Xmla(service) => service.catalog.is_some(),
        }
    }

    /// The model's name, when the connection knows it.
    fn model_name(&self) -> Option<&str> {
        match &self.service {
            Service::PowerBi(service) => match &service.model {
                Some(ModelName::Name(name)) => Some(name),
                _ => None,
            },
            Service::Xmla(service) => service.catalog.as_deref(),
        }
    }

    /// Identifies the model *and* whose view of it this is.
    async fn cache_key(&self) -> StudioResult<String> {
        use sha2::{Digest as _, Sha256};
        let (place, account) = match &self.service {
            Service::PowerBi(service) => (
                format!("{}{}", service.base, service.model_path(&self.http).await?),
                service.token.clone(),
            ),
            Service::Xmla(service) => (
                format!("{}\n{:?}", service.url, service.catalog),
                format!("{:?}", service.login),
            ),
        };
        // Hashed so the credential is not kept a second time.
        let account = Sha256::digest(account.as_bytes());
        Ok(format!("{place}\n{account:?}\n{:?}", self.settings))
    }

    /// Names of the models here.
    async fn models(&self) -> StudioResult<Vec<String>> {
        match &self.service {
            Service::PowerBi(service) => {
                let mut names: Vec<String> = service
                    .models(&self.http)
                    .await?
                    .into_iter()
                    .map(|(_, name)| name)
                    .collect();
                names.dedup();
                Ok(names)
            }
            Service::Xmla(_) => {
                let set = self.discover("DBSCHEMA_CATALOGS", &[]).await?;
                Ok(catalog::texts(&set, "CATALOG_NAME"))
            }
        }
    }

    /// The product's name and version.
    async fn product(&self) -> StudioResult<(String, String)> {
        if matches!(self.service, Service::PowerBi(_)) {
            return Ok(("Power BI".to_string(), String::new()));
        }
        let property = [("PropertyName", "DBMSVersion".to_string())];
        let set = self.discover("DISCOVER_PROPERTIES", &property).await?;
        let version = catalog::texts(&set, "Value").into_iter().next();
        Ok((
            "SQL Server Analysis Services".to_string(),
            version.unwrap_or_default(),
        ))
    }

    /// Every result set of `query`, for the driver's own reads.
    async fn collect(&self, query: &str) -> StudioResult<Vec<MaterializedResultSet>> {
        let mut sets = Vec::new();
        let mut notes = Vec::new();
        let mut sink = Sink::collect(&mut sets, &mut notes);
        self.bounded(self.run(query, &mut sink, Session::None))
            .await?;
        Ok(sets)
    }

    async fn bounded<T>(&self, work: impl Future<Output = StudioResult<T>>) -> StudioResult<T> {
        let limit = self.timeout.unwrap_or(DEFAULT_COLLECT_TIMEOUT);
        tokio::time::timeout(limit, work)
            .await
            .unwrap_or(Err(StudioError::QueryTimeout(limit)))
    }

    /// One schema rowset of an Analysis Services server.
    async fn discover(
        &self,
        rowset: &str,
        restrictions: &[(&str, String)],
    ) -> StudioResult<MaterializedResultSet> {
        let Service::Xmla(service) = &self.service else {
            return Err(StudioError::NotImplemented("schema rowsets over REST"));
        };
        let mut properties = vec![("Content", "SchemaData".to_string())];
        if let Some(catalog) = &service.catalog
            && rowset != "DBSCHEMA_CATALOGS"
        {
            properties.push(("Catalog", catalog.clone()));
        }
        // Roles belong to one database, so the list of databases takes none.
        properties.extend(
            self.identity()
                .into_iter()
                .filter(|(name, _)| *name != "Roles" || rowset != "DBSCHEMA_CATALOGS"),
        );
        let body = xmla::discover(rowset, restrictions, &properties);
        let mut sets = Vec::new();
        let mut notes = Vec::new();
        let mut sink = Sink::collect(&mut sets, &mut notes);
        self.bounded(self.post(service, xmla::DISCOVER_ACTION, body, None, &mut sink))
            .await?;
        sets.into_iter().next().ok_or_else(|| no_result(service))
    }

    /// Run one query, sending what comes back to `sink`.
    async fn run(
        &self,
        query: &str,
        sink: &mut Sink<'_, '_>,
        session: Session<'_>,
    ) -> StudioResult<Outcome> {
        match &self.service {
            Service::PowerBi(service) => self.run_rest(service, query, sink).await,
            Service::Xmla(service) => {
                if service.catalog.is_none() {
                    return Err(no_model_error());
                }
                let request_id = uuid::Uuid::new_v4().to_string();
                let body = xmla::execute(query, &self.properties(service), session);
                let reply = self
                    .post(service, xmla::EXECUTE_ACTION, body, Some(&request_id), sink)
                    .await?;
                // Every query describes its columns, even with no rows.
                if reply.result_sets == 0 && !reply.abandoned {
                    return Err(no_result(service));
                }
                Ok(Outcome {
                    rows: reply.rows,
                    result_sets: reply.result_sets,
                    request_id: Some(request_id),
                })
            }
        }
    }

    fn properties(&self, service: &Xmla) -> Vec<(&'static str, String)> {
        let mut out = vec![
            ("Format", "Tabular".to_string()),
            ("Content", "SchemaData".to_string()),
        ];
        out.extend(service.catalog.clone().map(|c| ("Catalog", c)));
        if let Some(timeout) = self.timeout {
            out.push(("Timeout", timeout.as_secs().max(1).to_string()));
        }
        out.extend(self.identity());
        out
    }

    /// Whose view of the model every request asks for.
    fn identity(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        if !self.settings.roles.is_empty() {
            out.push(("Roles", self.settings.roles.join(",")));
        }
        if let Some(user) = &self.settings.effective_user_name {
            out.push(("EffectiveUserName", user.clone()));
        }
        out
    }

    /// Send one XML for Analysis request and read its answer.
    async fn post(
        &self,
        service: &Xmla,
        action: &str,
        body: String,
        request_id: Option<&str>,
        sink: &mut Sink<'_, '_>,
    ) -> StudioResult<xmla::Reply> {
        let request = xmla_request(&self.http, service, action, body, request_id);
        let response = sink
            .wait(&self.cancel, request.send())
            .await?
            .map_err(|e| StudioError::Connection(format!("cannot reach {}: {e}", service.host)))?;
        let status = response.status().as_u16();
        match status {
            200 => {}
            // A SOAP fault travels with status 500.
            500 => {
                let body = read_capped(response, MAX_ERROR_BYTES).await?;
                if !String::from_utf8_lossy(&body).contains("Envelope") {
                    return Err(http_error(service, status));
                }
                let reply = xmla::read_response(&body[..], sink, &self.cancel).await?;
                return if reply.result_sets == 0 {
                    Err(http_error(service, status))
                } else {
                    Ok(reply)
                };
            }
            401 => {
                let offered: Vec<String> = response
                    .headers()
                    .get_all("www-authenticate")
                    .iter()
                    .filter_map(|v| v.to_str().ok())
                    .map(str::to_lowercase)
                    .collect();
                let basic = offered.iter().any(|o| o.contains("basic"));
                return Err(if !offered.is_empty() && !basic {
                    StudioError::AuthenticationMessage(
                        DisplayMessage::new(
                            "services.errors.semantic_model_windows_only",
                            format!(
                                "{} only accepts Windows sign-in, which SQLLY does not support for Analysis Services. Ask for Basic authentication over HTTPS to be turned on for the endpoint",
                                service.host
                            ),
                        )
                        .with_arg("host", &service.host),
                    )
                } else {
                    StudioError::Authentication(format!(
                        "{} refused the sign-in (HTTP 401). Check the user name and password",
                        service.host
                    ))
                });
            }
            403 => {
                return Err(StudioError::PermissionDenied(format!(
                    "{} refused the request (HTTP 403)",
                    service.host
                )));
            }
            _ => return Err(http_error(service, status)),
        }
        let stream = response.bytes_stream().map_err(std::io::Error::other);
        let reader = tokio_util::io::StreamReader::new(Box::pin(stream));
        xmla::read_response(reader, sink, &self.cancel).await
    }

    async fn run_rest(
        &self,
        service: &PowerBi,
        query: &str,
        sink: &mut Sink<'_, '_>,
    ) -> StudioResult<Outcome> {
        let path = service.model_path(&self.http).await?.to_string();
        let mut refused = None;
        if !service.json_only.load(Ordering::Relaxed) {
            let mut body = json!({
                "query": query,
                "resultSetRowCountLimit": rest::ROW_LIMIT,
            });
            if let Some(map) = body.as_object_mut() {
                if let Some(timeout) = self.timeout {
                    map.insert("queryTimeout".into(), json!(timeout.as_secs().max(1)));
                }
                if !self.settings.roles.is_empty() {
                    map.insert("roles".into(), json!(self.settings.roles));
                }
                if let Some(user) = &self.settings.effective_user_name {
                    map.insert("effectiveUsername".into(), json!(user));
                }
            }
            let answer = self
                .post_rest(service, &format!("{path}/executeDaxQueries"), &body, sink)
                .await;
            match answer {
                Ok((body, request_id)) => {
                    let rows = rest::read_arrow(&body, sink).await?;
                    return Ok(Outcome {
                        rows,
                        result_sets: 1,
                        request_id,
                    });
                }
                // Refused before anything ran: the model may not be on a
                // capacity. The JSON request cannot test roles, and dropping
                // them would show rows the role hides.
                Err((error, true)) if self.settings.roles.is_empty() => refused = Some(error),
                Err((error, _)) => return Err(error),
            }
        }
        let mut body = json!({
            "queries": [{ "query": query }],
            "serializerSettings": { "includeNulls": true },
        });
        if let Some(user) = &self.settings.effective_user_name {
            body["impersonatedUserName"] = json!(user);
        }
        let (body, request_id) = match self
            .post_rest(service, &format!("{path}/executeQueries"), &body, sink)
            .await
        {
            Ok(answer) => answer,
            // Both refused: the first refusal is about the endpoint that can
            // do more, unless this one has a query error to report.
            Err((error @ (StudioError::QueryCancelled | StudioError::QueryExecution(_)), _)) => {
                return Err(error);
            }
            Err((error, _)) => return Err(refused.unwrap_or(error)),
        };
        if refused.is_some() {
            service.json_only.store(true, Ordering::Relaxed);
        }
        let rows = rest::read_json(&body, sink).await?;
        if body.len() >= rest::JSON_LIMIT_BYTES {
            sink.message(
                "Power BI stops writing rows at about 15 MB on this workspace, and this result is that large, so it may be incomplete. Filter or aggregate to be sure."
                    .to_string(),
            )?;
        }
        Ok(Outcome {
            rows,
            result_sets: 1,
            request_id,
        })
    }

    /// An error comes with whether the endpoint turned the request away
    /// before running it (400, 403, 404), as it does for a model it cannot
    /// serve. Throttling, outages and failed reads are not that.
    async fn post_rest(
        &self,
        service: &PowerBi,
        path: &str,
        body: &Value,
        sink: &mut Sink<'_, '_>,
    ) -> Result<(Vec<u8>, Option<String>), (StudioError, bool)> {
        let request = self
            .http
            .post(format!("{}{path}", service.base))
            .bearer_auth(&service.token)
            .header("Content-Type", "application/json")
            .body(body.to_string());
        let exchange = async {
            let response = request.send().await.map_err(|e| {
                let error = StudioError::Connection(format!("cannot reach Power BI: {e}"));
                (error, false)
            })?;
            let refused = matches!(response.status().as_u16(), 400 | 403 | 404);
            let request_id = response
                .headers()
                .get("requestid")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let response = checked(response).await.map_err(|error| (error, refused))?;
            let body = read_capped(response, MAX_BODY_BYTES)
                .await
                .map_err(|error| (error, false))?;
            Ok((body, request_id))
        };
        sink.wait(&self.cancel, exchange)
            .await
            .map_err(|error| (error, false))?
    }

    /// A session to run in, so Cancel can name it. Servers that give none
    /// still run the query; it just cannot be cancelled there.
    async fn begin_session(&self) -> StudioResult<Option<String>> {
        let Service::Xmla(service) = &self.service else {
            return Ok(None);
        };
        let body = xmla::execute("", &self.properties(service), Session::Begin);
        let (mut sets, mut notes) = (Vec::new(), Vec::new());
        let mut sink = Sink::collect(&mut sets, &mut notes);
        let reply = self
            .post(service, xmla::EXECUTE_ACTION, body, None, &mut sink)
            .await?;
        Ok(reply.session_id)
    }

    /// Close a session without holding up the result.
    fn end_session(&self, id: &str) {
        let Service::Xmla(service) = &self.service else {
            return;
        };
        let body = xmla::execute("", &[], Session::End(id));
        let request = xmla_request(&self.http, service, xmla::EXECUTE_ACTION, body, None);
        tokio::spawn(async move {
            let _ = tokio::time::timeout(CANCEL_TIMEOUT, request.send()).await;
        });
    }
}

fn no_result(service: &Xmla) -> StudioError {
    StudioError::QueryExecution(format!(
        "{} answered without an error but sent no result",
        service.host
    ))
}

fn http_error(service: &Xmla, status: u16) -> StudioError {
    StudioError::Connection(format!(
        "{} answered HTTP {status}, not an Analysis Services response. Check that the address ends in msmdpump.dll",
        service.host
    ))
}

fn xmla_request(
    http: &reqwest::Client,
    service: &Xmla,
    action: &str,
    body: String,
    request_id: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut request = http
        .post(&service.url)
        .header("SOAPAction", action)
        .header("Content-Type", "text/xml")
        // Plain XML both ways: no binary XML, no compression.
        .header("X-Transport-Caps-Negotiation-Flags", "1,0,0,0,0")
        .header("SspropInitAppName", "SQLLY")
        .body(body);
    if let Some(id) = request_id {
        request = request.header("X-AS-RequestID", id);
    }
    if let Some((user, password)) = &service.login {
        request = request.basic_auth(user, Some(password));
    }
    request
}

/// Cancels what a [`SemanticModelClient`] is running.
#[derive(Clone)]
pub struct SemanticModelCancelHandle {
    client: Arc<SemanticModelClient>,
}

/// What a cancel achieved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CancelOutcome {
    Idle,
    /// The server accepted the cancel.
    ServerConfirmed,
    /// SQLLY stopped reading; the query may still finish on the server.
    ClientOnly(String),
}

impl CancelOutcome {
    pub fn message(&self) -> Option<String> {
        match self {
            CancelOutcome::Idle => None,
            CancelOutcome::ServerConfirmed => Some(
                "Cancelled: SQLLY stopped reading results and the server confirmed the cancellation."
                    .to_string(),
            ),
            CancelOutcome::ClientOnly(reason) => Some(format!(
                "Stopped: SQLLY stopped reading results, but the query may still finish on the server ({reason})."
            )),
        }
    }
}

impl SemanticModelCancelHandle {
    pub fn running_session(&self) -> Option<SessionId> {
        self.client
            .running
            .lock()
            .as_ref()
            .map(|r| r.session_id.clone())
    }

    /// Stops reading at once; the returned future asks the server to stop.
    pub fn cancel(self) -> impl Future<Output = CancelOutcome> + Send + 'static {
        let running = self.client.running.lock().clone();
        self.client.cancel.cancel();
        async move {
            let Some(running) = running else {
                return CancelOutcome::Idle;
            };
            let Service::Xmla(service) = &self.client.service else {
                return CancelOutcome::ClientOnly(
                    "Power BI has no way to cancel a query from here".to_string(),
                );
            };
            let Some(id) = running.server_session else {
                return CancelOutcome::ClientOnly("the server gave no session to cancel".into());
            };
            let request = xmla_request(
                &self.client.http,
                service,
                xmla::EXECUTE_ACTION,
                xmla::cancel(&id),
                None,
            );
            let exchange = async {
                let response = request.send().await.map_err(|e| e.to_string())?;
                let status = response.status();
                let body = read_capped(response, MAX_ERROR_BYTES)
                    .await
                    .map_err(|e| e.to_string())?;
                let (mut sets, mut notes) = (Vec::new(), Vec::new());
                let mut sink = Sink::collect(&mut sets, &mut notes);
                xmla::read_response(&body[..], &mut sink, &CancellationToken::new())
                    .await
                    .map_err(|e| e.to_string())?;
                if status.is_success() {
                    Ok(())
                } else {
                    Err(format!("HTTP {}", status.as_u16()))
                }
            };
            let answer = tokio::time::timeout(CANCEL_TIMEOUT, exchange).await;
            self.client.end_session(&id);
            match answer {
                Ok(Ok(())) => CancelOutcome::ServerConfirmed,
                Ok(Err(reason)) => CancelOutcome::ClientOnly(reason),
                Err(_) => CancelOutcome::ClientOnly("the cancel request timed out".to_string()),
            }
        }
    }
}

pub fn cancel_handle(client: &Arc<SemanticModelClient>) -> SemanticModelCancelHandle {
    SemanticModelCancelHandle {
        client: Arc::clone(client),
    }
}

/// Put a cancel's outcome into the run's messages.
pub fn publish_cancel_outcome(
    events: &EventBus,
    session: Option<SessionId>,
    outcome: &CancelOutcome,
) {
    if let (Some(session_id), Some(text)) = (session, outcome.message()) {
        let _ = events.publish(EventPayload::Message { session_id, text });
    }
}

/// Run a script, streaming results through the shared driver contract. The
/// connection policy is applied to the whole script before anything is sent.
pub async fn execute_on_client(
    client: &SemanticModelClient,
    profile: &ConnectionProfile,
    text: &str,
    events: &EventBus,
    rows_tx: Option<&RowSender>,
) -> StudioResult<()> {
    if let Some(request) = CatalogRequest::parse(text) {
        let mut streamer = QueryStreamer::begin(events, rows_tx)?;
        let answer = tokio::select! {
            biased;
            _ = client.cancel.cancelled() => return Err(StudioError::QueryCancelled),
            answer = catalog::answer(client, &request) => answer,
        };
        let (set, notes) = answer?;
        let mut sets = vec![set];
        if !notes.is_empty() {
            sets.push(sqlly_intel::semantic_model::answer::notes_table(notes));
        }
        for set in sets {
            streamer.begin_result_set(set.columns).await?;
            for row in set.rows {
                if !streamer.push_row(row).await? {
                    break;
                }
            }
        }
        return streamer.finish().await;
    }
    sqlly_intel::query::safety::apply_connection_policy_for(profile, text)?;
    let mut streamer = QueryStreamer::begin(events, rows_tx)?;
    *client.running.lock() = Some(Running {
        session_id: streamer.session_id().clone(),
        server_session: None,
    });
    let outcome = run_script(client, text, &mut streamer).await;
    *client.running.lock() = None;
    outcome?;
    streamer.finish().await
}

async fn run_script(
    client: &SemanticModelClient,
    text: &str,
    streamer: &mut QueryStreamer<'_>,
) -> StudioResult<()> {
    let started = Instant::now();
    let session = client.begin_session().await?;
    if let Some(running) = client.running.lock().as_mut() {
        running.server_session.clone_from(&session);
    }
    let mut total = Outcome::default();
    let mut outcome = Ok(());
    for query in sqlly_lang::dax::queries(text) {
        let run = client
            .run(
                &text[query.start..query.end],
                &mut Sink::Stream(streamer),
                session.as_deref().map_or(Session::None, Session::In),
            )
            .await;
        match run {
            Ok(done) => {
                if done.result_sets == 0 {
                    streamer.statement_completed(0)?;
                }
                total.rows += done.rows;
                total.request_id = done.request_id.or(total.request_id);
            }
            Err(error) => {
                outcome = Err(match error {
                    StudioError::QueryExecution(message) => StudioError::QueryExecution(
                        sqlly_lang::dax::error_in_script(&message, text, query.start),
                    ),
                    other => other,
                });
                break;
            }
        }
    }
    // Cancel names this session, so it is the one to close it afterwards.
    if let Some(id) = &session
        && !client.cancel.is_cancelled()
    {
        client.end_session(id);
    }
    outcome?;
    streamer.server_statistics(ServerStatistics {
        request_id: total.request_id,
        client_duration_ms: Some(started.elapsed().as_secs_f64() * 1000.0),
        result_rows: Some(total.rows),
        ..ServerStatistics::default()
    })
}

/// The first result set of `text`: a catalog request, or a read held to the
/// same query-only rule as the editor.
pub async fn query_rows_on_client(
    client: &SemanticModelClient,
    text: &str,
) -> StudioResult<MaterializedResultSet> {
    if let Some(request) = CatalogRequest::parse(text) {
        let (set, notes) = client.bounded(catalog::answer(client, &request)).await?;
        for note in notes {
            tracing::info!("semantic model: {note}");
        }
        return Ok(set);
    }
    if let Some(found) = sqlly_intel::query::safety::dax::first_non_query(text) {
        return Err(found.into());
    }
    let mut first = None;
    for query in sqlly_lang::dax::queries(text) {
        let sets = client.collect(&text[query.start..query.end]).await?;
        first = first.or(sets.into_iter().next());
    }
    Ok(first.unwrap_or_default())
}

#[derive(Debug, Clone, Default)]
pub struct SemanticModelTransport;

#[async_trait::async_trait]
impl SqlTransport for SemanticModelTransport {
    /// Lists the models, which proves the sign-in, and finds the chosen one
    /// among them.
    async fn test_connection(&self, profile: &ConnectionProfile) -> StudioResult<()> {
        let client = open_client(profile).await?;
        let limit = profile.timeout();
        let check = async {
            let models = client.models().await?;
            // A model given by id is not in a list of names; ask for it.
            if let Service::PowerBi(service) = &client.service
                && let Some(ModelName::Id(_)) = &service.model
            {
                let path = service.model_path(&client.http).await?;
                service.get(&client.http, path, &[]).await?;
                return Ok(());
            }
            match client.model_name() {
                Some(name)
                    if !models
                        .iter()
                        .any(|m| m.to_lowercase() == name.to_lowercase()) =>
                {
                    Err(model_missing(name))
                }
                _ => Ok(()),
            }
        };
        tokio::time::timeout(limit, check)
            .await
            .unwrap_or_else(|_| {
                Err(StudioError::Connection(format!(
                    "timed out connecting to {} after {limit:?}",
                    sqlly_core::address_part(&profile.server)
                )))
            })
    }

    async fn list_databases(
        &self,
        profile: &ConnectionProfile,
    ) -> StudioResult<Vec<DatabaseSummary>> {
        let client = open_client(profile).await?;
        let models = client.bounded(client.models()).await?;
        Ok(models
            .into_iter()
            .map(|name| DatabaseSummary {
                name,
                state: "ONLINE".to_string(),
                compatibility_level: None,
            })
            .collect())
    }

    async fn execute_query(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        events: &EventBus,
        rows_tx: Option<&RowSender>,
    ) -> StudioResult<()> {
        let client = open_client(profile).await?;
        execute_on_client(&client, profile, sql, events, rows_tx).await
    }
}

#[cfg(test)]
mod tests;
