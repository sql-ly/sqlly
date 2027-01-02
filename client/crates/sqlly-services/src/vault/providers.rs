//! The five providers, over their documented HTTP APIs or their own command
//! line tools. The request formats and their sources are listed in
//! `plans/killer/streams/vault/inventory.md`.

use std::path::Path;
use std::time::{Duration, SystemTime};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use sqlly_core::external_secret::{ExternalCredentials, ExternalSecret, VaultLogin, VaultSecret};
use sqlly_core::{DisplayMessage, StudioError, StudioResult};

use super::broker::{Fetched, Lease, Provider};
use super::http::{self, Reply, malformed, refused, status_detail};
use super::{login, tool};
use crate::cloud_auth::aws;

const ONE_PASSWORD: &str = "1Password";
const VAULT: &str = "HashiCorp Vault";
const AWS: &str = "AWS Secrets Manager";
const AZURE: &str = "Azure Key Vault";
const CCP: &str = "CyberArk Central Credential Provider";
const CONJUR: &str = "CyberArk Conjur";
const AZURE_API_VERSION: &str = "2025-07-01";

pub(super) struct Providers;

#[async_trait::async_trait]
impl Provider for Providers {
    async fn fetch(&self, secret: &ExternalSecret) -> StudioResult<Fetched> {
        let credentials = match secret {
            ExternalSecret::HashicorpVault { .. } => return vault_fetch(secret).await,
            ExternalSecret::OnePassword {
                reference,
                username_reference,
                account,
            } => ExternalCredentials {
                username: match username_reference {
                    Some(reference) => Some(op_read(reference, account.as_deref()).await?),
                    None => None,
                },
                password: op_read(reference, account.as_deref()).await?,
            },
            ExternalSecret::AwsSecretsManager {
                secret_id,
                region,
                profile,
                password_field,
                username_field,
            } => {
                let value = aws_read(secret_id, region, profile.as_deref()).await?;
                fields_of(
                    AWS,
                    value,
                    password_field.as_deref(),
                    username_field.as_deref(),
                )?
            }
            ExternalSecret::AzureKeyVault {
                vault_url,
                secret,
                version,
                username_secret,
                tenant,
            } => {
                let token = azure_token(vault_url, tenant.as_deref()).await?;
                ExternalCredentials {
                    username: match username_secret {
                        Some(name) => Some(azure_read(vault_url, name, None, &token).await?),
                        None => None,
                    },
                    password: azure_read(vault_url, secret, version.as_deref(), &token).await?,
                }
            }
            ExternalSecret::CyberarkCcp {
                address,
                app_id,
                safe,
                object,
                client_cert_file,
                use_username,
            } => {
                let url = ccp_url(address, app_id, safe, object)?;
                let cert = client_cert_file.as_deref().map(Path::new);
                let reply = http::send(CCP, cert, |client| client.get(url)).await?;
                ccp_answer(reply, *use_username)?
            }
            ExternalSecret::CyberarkConjur {
                address,
                account,
                login,
                variable,
                username_variable,
            } => {
                let api_key = login::read(secret).await?;
                let token = conjur_token(address, account, login, api_key).await?;
                ExternalCredentials {
                    username: match username_variable {
                        Some(name) => Some(conjur_read(address, account, name, &token).await?),
                        None => None,
                    },
                    password: conjur_read(address, account, variable, &token).await?,
                }
            }
        };
        Ok(Fetched {
            credentials,
            lease: None,
        })
    }

    async fn renew(&self, lease: &Lease) -> StudioResult<Duration> {
        let server = VaultServer::of(lease);
        // Vault ends a lease with the token that made it, so both are kept.
        let token_ttl = if lease.owns_token {
            let answer = server
                .post(
                    &["auth", "token", "renew-self"],
                    Some(&lease.token),
                    json!({}),
                )
                .await?;
            token_life(&answer)
        } else {
            None
        };
        let answer = server
            .post(
                &["sys", "leases", "renew"],
                Some(&lease.token),
                json!({ "lease_id": lease.id }),
            )
            .await?;
        let ttl =
            seconds(&answer["lease_duration"]).ok_or_else(|| malformed(VAULT, "lease_duration"))?;
        Ok(token_ttl.map_or(ttl, |token| token.min(ttl)))
    }

    async fn revoke(&self, lease: &Lease) -> StudioResult<()> {
        let server = VaultServer::of(lease);
        // Ending a token ends its leases too, and Vault's default policy
        // allows that but not `sys/leases/revoke`.
        if lease.owns_token {
            server
                .post(
                    &["auth", "token", "revoke-self"],
                    Some(&lease.token),
                    json!({}),
                )
                .await?;
        } else {
            server
                .post(
                    &["sys", "leases", "revoke"],
                    Some(&lease.token),
                    json!({ "lease_id": lease.id }),
                )
                .await?;
        }
        Ok(())
    }
}

/// Text of a success, or the provider's own message for anything else.
fn text(
    provider: &'static str,
    reply: Reply,
    message: fn(&Value) -> String,
) -> StudioResult<String> {
    if (200..300).contains(&reply.status) {
        // Bytes that are not text would be sent as a different password.
        return String::from_utf8(reply.body).map_err(|_| malformed(provider, "text"));
    }
    let answer: Value = serde_json::from_slice(&reply.body).unwrap_or_default();
    Err(refused(
        provider,
        &status_detail(reply.status, &message(&answer)),
    ))
}

fn parsed(
    provider: &'static str,
    reply: Reply,
    message: fn(&Value) -> String,
) -> StudioResult<Value> {
    let text = text(provider, reply, message)?;
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&text).map_err(|_| malformed(provider, "JSON"))
}

/// A JSON value as the text a login needs. Nothing else is a password.
fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn field(provider: &'static str, object: &Value, name: &str) -> StudioResult<String> {
    object
        .get(name)
        .and_then(scalar)
        .ok_or_else(|| malformed(provider, name))
}

fn seconds(value: &Value) -> Option<Duration> {
    value.as_u64().map(Duration::from_secs)
}

// 1Password

async fn op_read(reference: &str, account: Option<&str>) -> StudioResult<String> {
    let output = tool::run(ONE_PASSWORD, "op", &op_args(reference, account)).await?;
    String::from_utf8(output).map_err(|_| malformed(ONE_PASSWORD, "text"))
}

fn op_args(reference: &str, account: Option<&str>) -> Vec<String> {
    let mut args = vec!["read".to_string(), "--no-newline".to_string()];
    // One argument, so a value cannot be taken for another option.
    args.extend(account.map(|account| format!("--account={account}")));
    args.push(reference.to_string());
    args
}

// HashiCorp Vault

struct VaultServer<'a> {
    address: &'a str,
    namespace: Option<&'a str>,
}

fn vault_message(answer: &Value) -> String {
    let errors = answer["errors"].as_array().map(Vec::as_slice);
    errors
        .unwrap_or_default()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("; ")
}

impl<'a> VaultServer<'a> {
    fn of(lease: &'a Lease) -> Self {
        Self {
            address: &lease.address,
            namespace: lease.namespace.as_deref(),
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        url: url::Url,
        token: Option<&str>,
        body: Option<Value>,
    ) -> StudioResult<Value> {
        let reply = http::send(VAULT, None, |client| {
            let mut request = client
                .request(method, url)
                .header("X-Vault-Request", "true");
            if let Some(namespace) = self.namespace {
                request = request.header("X-Vault-Namespace", namespace);
            }
            if let Some(token) = token {
                request = request.header("X-Vault-Token", token);
            }
            match body {
                Some(body) => request.json(&body),
                None => request,
            }
        })
        .await?;
        parsed(VAULT, reply, vault_message)
    }

    async fn post(&self, path: &[&str], token: Option<&str>, body: Value) -> StudioResult<Value> {
        let segments = std::iter::once("v1").chain(path.iter().copied());
        let url = http::join(VAULT, self.address, segments)?;
        self.send(reqwest::Method::POST, url, token, Some(body))
            .await
    }

    /// Best effort: an unused token ends by itself.
    async fn drop_token(&self, token: &str) {
        if let Err(error) = self
            .post(&["auth", "token", "revoke-self"], Some(token), json!({}))
            .await
        {
            tracing::debug!(%error, "a Vault token could not be revoked");
        }
    }

    /// The token to read with, and its lifetime when it was made just now.
    async fn sign_in(
        &self,
        secret: &ExternalSecret,
        login: &VaultLogin,
    ) -> StudioResult<(String, Option<Duration>)> {
        let (role_id, mount) = match login {
            VaultLogin::Token => return Ok((vault_token().await?, None)),
            VaultLogin::AppRole { role_id, mount } => (role_id, mount),
        };
        let secret_id = login::read(secret).await?;
        let mut path = vec!["auth"];
        path.extend(mount.trim_matches('/').split('/'));
        path.push("login");
        let answer = self
            .post(
                &path,
                None,
                json!({ "role_id": role_id, "secret_id": secret_id }),
            )
            .await?;
        let token = field(VAULT, &answer["auth"], "client_token")?;
        Ok((token, token_life(&answer)))
    }
}

/// A token's time to live. Zero means it does not end.
fn token_life(answer: &Value) -> Option<Duration> {
    seconds(&answer["auth"]["lease_duration"]).filter(|ttl| !ttl.is_zero())
}

/// `VAULT_TOKEN`, then the file `vault login` writes.
async fn vault_token() -> StudioResult<String> {
    let from_env = std::env::var("VAULT_TOKEN").ok();
    let token = match from_env.filter(|token| !token.trim().is_empty()) {
        Some(token) => token,
        None => match dirs::home_dir() {
            Some(home) => tokio::fs::read_to_string(home.join(".vault-token"))
                .await
                .unwrap_or_default(),
            None => String::new(),
        },
    };
    let token = token.trim();
    if token.is_empty() {
        return Err(StudioError::AuthenticationMessage(DisplayMessage::new(
            "workbench.vault.errors.vault_token",
            "There is no HashiCorp Vault token. Run vault login, or set VAULT_TOKEN.",
        )));
    }
    Ok(token.to_string())
}

fn vault_url(address: &str, secret: &VaultSecret) -> StudioResult<url::Url> {
    let (mount, middle, name) = match secret {
        VaultSecret::Kv1 { mount, path, .. } => (mount, None, path),
        VaultSecret::Kv2 { mount, path, .. } => (mount, Some("data"), path),
        VaultSecret::DatabaseDynamic { mount, role } => (mount, Some("creds"), role),
        VaultSecret::DatabaseStatic { mount, role } => (mount, Some("static-creds"), role),
    };
    let segments = std::iter::once("v1")
        .chain(mount.trim_matches('/').split('/'))
        .chain(middle)
        .chain(name.trim_matches('/').split('/'));
    let mut url = http::join(VAULT, address, segments)?;
    if let VaultSecret::Kv2 {
        version: Some(version),
        ..
    } = secret
    {
        url.query_pairs_mut()
            .append_pair("version", &version.to_string());
    }
    Ok(url)
}

async fn vault_fetch(secret: &ExternalSecret) -> StudioResult<Fetched> {
    let ExternalSecret::HashicorpVault {
        address,
        namespace,
        login,
        secret: wanted,
    } = secret
    else {
        return Err(malformed(VAULT, "a Vault reference"));
    };
    let server = VaultServer {
        address,
        namespace: namespace.as_deref(),
    };
    let url = vault_url(address, wanted)?;
    let (token, token_ttl) = server.sign_in(secret, login).await?;
    let owns_token = matches!(login, VaultLogin::AppRole { .. });
    let outcome = server
        .send(reqwest::Method::GET, url, Some(&token), None)
        .await
        .and_then(|answer| {
            let credentials = vault_credentials(&answer, wanted)?;
            Ok((credentials, answer))
        });
    let leased = matches!(wanted, VaultSecret::DatabaseDynamic { .. });
    if owns_token && (!leased || outcome.is_err()) {
        server.drop_token(&token).await;
    }
    let (credentials, answer) = outcome?;
    let lease = if leased {
        let ttl = seconds(&answer["lease_duration"])
            .filter(|ttl| !ttl.is_zero())
            .ok_or_else(|| malformed(VAULT, "lease_duration"))?;
        Some(Lease {
            id: field(VAULT, &answer, "lease_id")?,
            address: address.clone(),
            namespace: namespace.clone(),
            token,
            owns_token,
            renewable: answer["renewable"].as_bool().unwrap_or(false),
            ttl: token_ttl.map_or(ttl, |token| token.min(ttl)),
        })
    } else {
        None
    };
    Ok(Fetched { credentials, lease })
}

fn vault_credentials(answer: &Value, secret: &VaultSecret) -> StudioResult<ExternalCredentials> {
    let data = &answer["data"];
    let (data, password, username) = match secret {
        VaultSecret::Kv1 {
            password_field,
            username_field,
            ..
        } => (data, password_field.as_str(), username_field.as_deref()),
        VaultSecret::Kv2 {
            password_field,
            username_field,
            ..
        } => (
            &data["data"],
            password_field.as_str(),
            username_field.as_deref(),
        ),
        VaultSecret::DatabaseDynamic { .. } | VaultSecret::DatabaseStatic { .. } => {
            (data, "password", Some("username"))
        }
    };
    Ok(ExternalCredentials {
        username: username.map(|name| field(VAULT, data, name)).transpose()?,
        password: field(VAULT, data, password)?,
    })
}

// AWS Secrets Manager

fn aws_url(region: &str) -> String {
    let domain = if region.starts_with("cn-") {
        "amazonaws.com.cn"
    } else {
        "amazonaws.com"
    };
    format!("https://secretsmanager.{region}.{domain}/")
}

fn aws_message(answer: &Value) -> String {
    let code = answer["__type"].as_str().unwrap_or_default();
    let code = code.rsplit('#').next().unwrap_or_default();
    let message = answer["message"]
        .as_str()
        .or_else(|| answer["Message"].as_str())
        .unwrap_or_default();
    format!("{code} {message}")
}

async fn aws_read(secret_id: &str, region: &str, profile: Option<&str>) -> StudioResult<String> {
    let identity = aws::load_credentials(region, profile)
        .await
        .map_err(|error| refused(AWS, &error.to_string()))?;
    let url = aws_url(region);
    let body = json!({ "SecretId": secret_id }).to_string();
    let headers = [
        ("content-type", "application/x-amz-json-1.1"),
        ("x-amz-target", "secretsmanager.GetSecretValue"),
    ];
    let signed = aws::sign_api_request(
        aws::ApiRequest {
            method: "POST",
            url: &url,
            headers: &headers,
            body: body.as_bytes(),
            service: "secretsmanager",
            region,
        },
        &identity,
        SystemTime::now(),
    )
    .map_err(|error| refused(AWS, &error.to_string()))?;
    let reply = http::send(AWS, None, |client| {
        let mut request = client.post(&url).body(body.clone());
        for (name, value) in headers {
            request = request.header(name, value);
        }
        for (name, value) in &signed {
            request = request.header(name, value);
        }
        request
    })
    .await?;
    aws_value(&parsed(AWS, reply, aws_message)?)
}

fn aws_value(answer: &Value) -> StudioResult<String> {
    if let Some(text) = answer["SecretString"].as_str() {
        return Ok(text.to_string());
    }
    answer["SecretBinary"]
        .as_str()
        .and_then(|encoded| BASE64.decode(encoded).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .ok_or_else(|| malformed(AWS, "SecretString"))
}

/// Pick the login out of a secret that is one value or a JSON object.
fn fields_of(
    provider: &'static str,
    value: String,
    password: Option<&str>,
    username: Option<&str>,
) -> StudioResult<ExternalCredentials> {
    let object = serde_json::from_str::<Value>(&value)
        .ok()
        .filter(Value::is_object);
    let password = match (password, &object) {
        (Some(name), Some(object)) => field(provider, object, name)?,
        (Some(name), None) => return Err(malformed(provider, name)),
        // Several values and none chosen: the whole text is no password.
        (None, Some(_)) => {
            return Err(StudioError::AuthenticationMessage(
                DisplayMessage::new(
                    "workbench.vault.errors.choose_field",
                    format!(
                        "This secret in {provider} holds several values. Name the one with the password in the connection."
                    ),
                )
                .with_arg("provider", provider),
            ));
        }
        (None, None) => value,
    };
    let username = username
        .map(|name| {
            object
                .as_ref()
                .ok_or_else(|| malformed(provider, name))
                .and_then(|object| field(provider, object, name))
        })
        .transpose()?;
    Ok(ExternalCredentials { username, password })
}

// Azure Key Vault

struct AzureCloud {
    resource: &'static str,
    sign_in: &'static str,
}

/// The cloud a vault address belongs to; `ExternalSecret::problem` has
/// already refused every other host.
fn azure_cloud(vault_url: &str) -> AzureCloud {
    let host = url::Url::parse(vault_url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_ascii_lowercase))
        .unwrap_or_default();
    if host.ends_with(".azure.cn") {
        AzureCloud {
            resource: "https://vault.azure.cn",
            sign_in: "https://login.partner.microsoftonline.cn",
        }
    } else if host.ends_with(".usgovcloudapi.net") {
        AzureCloud {
            resource: "https://vault.usgovcloudapi.net",
            sign_in: "https://login.microsoftonline.us",
        }
    } else {
        AzureCloud {
            resource: "https://vault.azure.net",
            sign_in: "https://login.microsoftonline.com",
        }
    }
}

/// A service principal from the environment, else the `az login` session.
async fn azure_token(vault_url: &str, tenant: Option<&str>) -> StudioResult<String> {
    let cloud = azure_cloud(vault_url);
    let variable = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    if let (Some(env_tenant), Some(id), Some(key)) = (
        variable("AZURE_TENANT_ID"),
        variable("AZURE_CLIENT_ID"),
        variable("AZURE_CLIENT_SECRET"),
    ) {
        let tenant = tenant.unwrap_or(&env_tenant);
        let url = http::join(AZURE, cloud.sign_in, [tenant, "oauth2", "v2.0", "token"])?;
        let body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "client_credentials")
            .append_pair("client_id", &id)
            .append_pair("client_secret", &key)
            .append_pair("scope", &format!("{}/.default", cloud.resource))
            .finish();
        let reply = http::send(AZURE, None, |client| {
            client
                .post(url)
                .header("content-type", "application/x-www-form-urlencoded")
                .body(body)
        })
        .await?;
        let answer = parsed(AZURE, reply, |answer| {
            answer["error_description"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })?;
        return field(AZURE, &answer, "access_token");
    }
    let output = tool::run(AZURE, "az", &az_args(cloud.resource, tenant)).await?;
    let answer: Value =
        serde_json::from_slice(&output).map_err(|_| malformed(AZURE, "accessToken"))?;
    field(AZURE, &answer, "accessToken")
}

fn az_args(resource: &str, tenant: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "account".to_string(),
        "get-access-token".to_string(),
        format!("--resource={resource}"),
        "--output=json".to_string(),
    ];
    args.extend(tenant.map(|tenant| format!("--tenant={tenant}")));
    args
}

fn azure_message(answer: &Value) -> String {
    let part = |name: &str| answer["error"][name].as_str().unwrap_or_default();
    format!("{} {}", part("code"), part("message"))
}

async fn azure_read(
    vault_url: &str,
    name: &str,
    version: Option<&str>,
    token: &str,
) -> StudioResult<String> {
    let mut url = http::join(
        AZURE,
        vault_url,
        ["secrets", name].into_iter().chain(version),
    )?;
    url.query_pairs_mut()
        .append_pair("api-version", AZURE_API_VERSION);
    let reply = http::send(AZURE, None, |client| client.get(url).bearer_auth(token)).await?;
    field(AZURE, &parsed(AZURE, reply, azure_message)?, "value")
}

// CyberArk

fn ccp_url(address: &str, app_id: &str, safe: &str, object: &str) -> StudioResult<url::Url> {
    let mut url = http::join(CCP, address, ["AIMWebService", "api", "Accounts"])?;
    url.query_pairs_mut()
        .append_pair("AppID", app_id)
        .append_pair("Query", &format!("Safe={safe};Object={object}"));
    Ok(url)
}

fn ccp_message(answer: &Value) -> String {
    let part = |name: &str| answer[name].as_str().unwrap_or_default();
    format!("{} {}", part("ErrorCode"), part("ErrorMsg"))
}

fn ccp_answer(reply: Reply, use_username: bool) -> StudioResult<ExternalCredentials> {
    let answer = parsed(CCP, reply, ccp_message)?;
    // The spelling of the user name property differs between versions.
    let username = || {
        answer
            .as_object()?
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("username"))
            .and_then(|(_, value)| scalar(value))
    };
    Ok(ExternalCredentials {
        username: if use_username {
            Some(username().ok_or_else(|| malformed(CCP, "UserName"))?)
        } else {
            None
        },
        password: field(CCP, &answer, "Content")?,
    })
}

fn conjur_message(answer: &Value) -> String {
    answer["error"]["message"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

async fn conjur_token(
    address: &str,
    account: &str,
    login: &str,
    api_key: String,
) -> StudioResult<String> {
    let url = http::join(CONJUR, address, ["authn", account, login, "authenticate"])?;
    let reply = http::send(CONJUR, None, |client| {
        client
            .post(url)
            .header("content-type", "text/plain")
            .header("accept-encoding", "base64")
            .body(api_key)
    })
    .await?;
    let answer = text(CONJUR, reply, conjur_message)?;
    Ok(conjur_token_text(&answer))
}

/// The token as base64. An older server ignores the asked-for encoding and
/// sends the JSON token itself.
fn conjur_token_text(answer: &str) -> String {
    let answer = answer.trim();
    if answer.starts_with('{') {
        BASE64.encode(answer)
    } else {
        answer.to_string()
    }
}

async fn conjur_read(
    address: &str,
    account: &str,
    variable: &str,
    token: &str,
) -> StudioResult<String> {
    let url = http::join(CONJUR, address, ["secrets", account, "variable", variable])?;
    let reply = http::send(CONJUR, None, |client| {
        client
            .get(url)
            .header("authorization", format!("Token token=\"{token}\""))
    })
    .await?;
    text(CONJUR, reply, conjur_message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers one request per reply on loopback and returns what was asked.
    async fn serve(
        replies: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut asked = Vec::new();
            for (status, body) in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let read = stream.read(&mut buffer).await.unwrap();
                    request.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    let Some(end) = text.find("\r\n\r\n") else {
                        assert!(read > 0, "request ended early");
                        continue;
                    };
                    let length = text
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length:"))
                        .map_or(0, |value| value.trim().parse::<usize>().unwrap());
                    if request.len() >= end + 4 + length {
                        break;
                    }
                }
                asked.push(String::from_utf8_lossy(&request).into_owned());
                let answer = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(answer.as_bytes()).await.unwrap();
            }
            asked
        });
        (address, task)
    }

    fn dynamic(address: &str) -> ExternalSecret {
        ExternalSecret::HashicorpVault {
            address: address.into(),
            namespace: Some("team".into()),
            login: VaultLogin::AppRole {
                role_id: "role".into(),
                mount: "approle".into(),
            },
            secret: VaultSecret::DatabaseDynamic {
                mount: "database".into(),
                role: "readonly".into(),
            },
        }
    }

    #[tokio::test]
    async fn a_vault_login_is_leased_renewed_and_revoked() {
        keyring::mock::install();
        let (address, server) = serve(vec![
            (200, r#"{"auth":{"client_token":"tok","lease_duration":600}}"#),
            (
                200,
                r#"{"lease_id":"database/creds/readonly/1","lease_duration":3600,"renewable":true,"data":{"username":"v-1","password":"pw"}}"#,
            ),
            (200, r#"{"auth":{"lease_duration":600}}"#),
            (200, r#"{"lease_id":"database/creds/readonly/1","lease_duration":900}"#),
            (204, ""),
        ])
        .await;
        let secret = dynamic(&address);
        login::save(&secret, "the-secret-id").unwrap();
        let fetched = Providers.fetch(&secret).await.unwrap();
        assert_eq!(fetched.credentials.username.as_deref(), Some("v-1"));
        assert_eq!(fetched.credentials.password, "pw");
        let lease = fetched.lease.unwrap();
        // The token ends first, and the login with it.
        assert_eq!(lease.ttl, Duration::from_secs(600));
        assert_eq!(
            Providers.renew(&lease).await.unwrap(),
            Duration::from_secs(600)
        );
        Providers.revoke(&lease).await.unwrap();
        let asked = server.await.unwrap();
        let paths: Vec<&str> = asked
            .iter()
            .filter_map(|request| request.split(' ').nth(1))
            .collect();
        assert_eq!(
            paths,
            [
                "/v1/auth/approle/login",
                "/v1/database/creds/readonly",
                "/v1/auth/token/renew-self",
                "/v1/sys/leases/renew",
                "/v1/auth/token/revoke-self",
            ]
        );
        assert!(asked[1].to_ascii_lowercase().contains("x-vault-token: tok"));
        assert!(
            asked[1]
                .to_ascii_lowercase()
                .contains("x-vault-namespace: team")
        );
        login::remove(&secret).unwrap();
    }

    #[tokio::test]
    async fn a_lease_made_with_the_persons_own_token_leaves_the_token_alone() {
        let (address, server) = serve(vec![(204, "")]).await;
        let lease = Lease {
            id: "database/creds/readonly/1".into(),
            address,
            namespace: None,
            token: "tok".into(),
            owns_token: false,
            renewable: true,
            ttl: Duration::from_secs(600),
        };
        Providers.revoke(&lease).await.unwrap();
        let asked = server.await.unwrap();
        assert!(asked[0].starts_with("POST /v1/sys/leases/revoke "));
        assert!(asked[0].contains("database/creds/readonly/1"));
    }

    #[test]
    fn azure_signs_in_to_the_cloud_the_vault_is_in() {
        for (vault, sign_in) in [
            (
                "https://v.vault.azure.net",
                "https://login.microsoftonline.com",
            ),
            (
                "https://v.vault.azure.cn",
                "https://login.partner.microsoftonline.cn",
            ),
            (
                "https://v.vault.usgovcloudapi.net",
                "https://login.microsoftonline.us",
            ),
        ] {
            assert_eq!(azure_cloud(vault).sign_in, sign_in);
        }
    }

    #[tokio::test]
    async fn a_refusal_names_the_reason_and_not_the_sign_in() {
        keyring::mock::install();
        let (address, server) =
            serve(vec![(403, r#"{"errors":["invalid role or secret ID"]}"#)]).await;
        let secret = dynamic(&address);
        login::save(&secret, "the-secret-id").unwrap();
        let error = Providers.fetch(&secret).await.err().unwrap().to_string();
        assert!(error.contains("invalid role or secret ID"), "{error}");
        assert!(!error.contains("the-secret-id"), "{error}");
        server.await.unwrap();
        login::remove(&secret).unwrap();
        let error = Providers.fetch(&secret).await.err().unwrap().to_string();
        assert!(error.contains("VAULT_SECRET_ID"), "{error}");
    }

    #[test]
    fn key_value_paths_follow_the_engine_version() {
        let kv = |version| VaultSecret::Kv2 {
            mount: "team/kv".into(),
            path: "/prod/db".into(),
            password_field: "pw".into(),
            username_field: None,
            version,
        };
        let url = |secret: &VaultSecret| {
            vault_url("https://v.example.com", secret)
                .unwrap()
                .to_string()
        };
        assert_eq!(
            url(&kv(Some(3))),
            "https://v.example.com/v1/team/kv/data/prod/db?version=3"
        );
        let answer = json!({"data": {"data": {"pw": "x"}}});
        assert_eq!(vault_credentials(&answer, &kv(None)).unwrap().password, "x");
        // A deleted version answers without data.
        assert!(vault_credentials(&json!({"data": {"data": null}}), &kv(None)).is_err());
        assert!(vault_credentials(&json!({"data": {"data": {"pw": {}}}}), &kv(None)).is_err());
    }

    #[test]
    fn a_json_secret_never_becomes_the_password_whole() {
        let json = r#"{"username":"app","password":"pw","port":5432}"#.to_string();
        assert!(fields_of(AWS, json.clone(), None, None).is_err());
        let picked = fields_of(AWS, json.clone(), Some("password"), Some("username")).unwrap();
        assert_eq!(
            (picked.username.as_deref(), picked.password.as_str()),
            (Some("app"), "pw")
        );
        assert!(fields_of(AWS, json, Some("missing"), None).is_err());
        assert!(fields_of(AWS, "plain".into(), Some("password"), None).is_err());
        assert_eq!(
            fields_of(AWS, "plain".into(), None, None).unwrap().password,
            "plain"
        );
        assert_eq!(aws_value(&json!({"SecretBinary": "cHc="})).unwrap(), "pw");
        assert!(aws_value(&json!({})).is_err());
    }

    #[test]
    fn cyberark_answers_are_read_and_queries_encoded() {
        let url = ccp_url("https://c.example.com/", "my app", "A&B", "o#1").unwrap();
        assert_eq!(
            url.as_str(),
            "https://c.example.com/AIMWebService/api/Accounts?AppID=my+app&Query=Safe%3DA%26B%3BObject%3Do%231"
        );
        let reply = |status, body: &str| Reply {
            status,
            body: body.as_bytes().to_vec(),
        };
        let good = reply(200, r#"{"Content":"pw","Username":"app"}"#);
        assert_eq!(
            ccp_answer(good, true).unwrap().username.as_deref(),
            Some("app")
        );
        assert!(ccp_answer(reply(200, r#"{"Content":"pw"}"#), true).is_err());
        let refused = reply(404, r#"{"ErrorCode":"APPAP004E","ErrorMsg":"not found"}"#);
        let error = ccp_answer(refused, false).err().unwrap().to_string();
        assert!(error.contains("APPAP004E"), "{error}");
        assert_eq!(conjur_token_text(r#"{"a":1}"#), "eyJhIjoxfQ==");
        assert_eq!(conjur_token_text("eyJhIjoxfQ==\n"), "eyJhIjoxfQ==");
    }

    #[test]
    fn tool_arguments_keep_values_inside_one_argument() {
        assert_eq!(
            op_args("op://v/i/f", Some("--help")),
            ["read", "--no-newline", "--account=--help", "op://v/i/f"]
        );
        assert_eq!(
            az_args("https://vault.azure.net", Some("t"))
                .last()
                .unwrap(),
            "--tenant=t"
        );
        assert_eq!(
            azure_cloud("https://x.vault.usgovcloudapi.net").resource,
            "https://vault.usgovcloudapi.net"
        );
    }
}
