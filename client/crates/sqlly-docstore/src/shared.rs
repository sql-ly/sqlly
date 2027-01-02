//! What the HTTP stores have in common: exact numbers, `Operation {json}`
//! statements, page cursors and one guarded HTTP client.

use std::borrow::Cow;
use std::error::Error as _;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::Method;
use reqwest::header::HeaderMap;
use serde_json::{Map, Value};
use sqlly_core::{ConnectionProfile, TlsMode};
use sqlly_engines::ssh::{TunnelManager, server_name_behind_tunnel};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{Effect, StoreError};

/// The one key of the object that stands for a number JSON readers would
/// round: `{"$number": "12345678901234567890.5"}`.
pub const NUMBER_TAG: &str = "$number";

/// The digits behind a value made by [`number_value`], when it was too precise
/// for an ordinary JSON number.
pub fn exact_number(value: &Value) -> Option<&str> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object
        .get(NUMBER_TAG)?
        .as_str()
        .filter(|text| is_json_number(text))
}

/// `token` as a JSON number when that keeps every digit, else tagged text.
pub(crate) fn number_value(token: &str) -> Value {
    if is_json_number(token)
        && fits(token)
        && let Ok(number) = serde_json::from_str::<Value>(token)
    {
        return number;
    }
    tagged(token)
}

fn tagged(token: &str) -> Value {
    let mut object = Map::new();
    object.insert(NUMBER_TAG.to_string(), Value::String(token.to_string()));
    Value::Object(object)
}

fn is_json_number(token: &str) -> bool {
    let rest = token.strip_prefix('-').unwrap_or(token);
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], Some(&rest[at + 1..])),
        None => (rest, None),
    };
    let (whole, fraction) = match mantissa.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (mantissa, None),
    };
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    digits(whole)
        && (whole == "0" || !whole.starts_with('0'))
        && fraction.is_none_or(digits)
        && exponent.is_none_or(|text| digits(text.strip_prefix(['+', '-']).unwrap_or(text)))
}

fn fits(token: &str) -> bool {
    if token != "-0" && (token.parse::<i64>().is_ok() || token.parse::<u64>().is_ok()) {
        return true;
    }
    match token.parse::<f64>() {
        Ok(number) if number.is_finite() => {
            let exact = decimal_form(token);
            exact.is_some() && exact == decimal_form(&format!("{number:e}"))
        }
        _ => false,
    }
}

/// Sign, digits without outer zeros, and power of ten: equal for equal
/// numbers however they are written.
fn decimal_form(token: &str) -> Option<(bool, String, i64)> {
    let (negative, rest) = match token.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, token),
    };
    let (mantissa, exponent) = match rest.find(['e', 'E']) {
        Some(at) => (&rest[..at], rest[at + 1..].parse::<i64>().ok()?),
        None => (rest, 0),
    };
    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let digits = digits.trim_start_matches('0');
    let trimmed = digits.trim_end_matches('0');
    if trimmed.is_empty() {
        return Some((negative, String::new(), 0));
    }
    let exponent = exponent
        .checked_sub(i64::try_from(fraction.len()).ok()?)?
        .checked_add(i64::try_from(digits.len() - trimmed.len()).ok()?)?;
    Some((negative, trimmed.to_string(), exponent))
}

/// Parse JSON without rounding any number.
pub(crate) fn parse_json(text: &str) -> Result<Value, String> {
    serde_json::from_str(&tag_long_numbers(text)).map_err(|error| error.to_string())
}

fn tag_long_numbers(text: &str) -> Cow<'_, str> {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at += 1;
            }
            b'-' | b'0'..=b'9' => {
                let start = at;
                while at < bytes.len()
                    && matches!(bytes[at], b'0'..=b'9' | b'+' | b'-' | b'.' | b'e' | b'E')
                {
                    at += 1;
                }
                let token = &text[start..at];
                if is_json_number(token) && !fits(token) {
                    out.push_str(&text[copied..start]);
                    out.push_str(&tagged(token).to_string());
                    copied = at;
                }
            }
            _ => at += 1,
        }
    }
    if copied == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// `value` as JSON, with every tagged number written as the number it is.
pub(crate) fn json_text(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    if let Some(digits) = exact_number(value) {
        out.push_str(digits);
        return;
    }
    match value {
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (index, (name, field)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&Value::String(name.clone()).to_string());
                out.push(':');
                write_json(field, out);
            }
            out.push('}');
        }
        scalar => out.push_str(&scalar.to_string()),
    }
}

/// A statement written as an operation name and its JSON arguments.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Operation {
    pub name: String,
    pub body: Map<String, Value>,
}

impl Operation {
    /// Take a required text argument out of the body.
    pub fn take_text(&mut self, key: &str) -> Result<String, StoreError> {
        self.take_optional_text(key)?.ok_or_else(|| {
            StoreError::Failed(format!("{} needs \"{key}\" with a text value", self.name))
        })
    }

    pub fn take_optional_text(&mut self, key: &str) -> Result<Option<String>, StoreError> {
        match self.body.remove(key) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(_) => Err(StoreError::Failed(format!("\"{key}\" must be text"))),
        }
    }
}

/// `None` when `statement` is not `Name {json}`; an error when it is but the
/// JSON is broken.
pub(crate) fn parse_operation(statement: &str) -> Option<Result<Operation, StoreError>> {
    let text = skip_line_comments(statement);
    let end = text
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(text.len());
    let (name, rest) = text.split_at(end);
    let rest = rest.trim_start();
    // `SELECT {"id": c.id} FROM c` is a query that builds an object.
    if name.is_empty() || name.eq_ignore_ascii_case("select") || !rest.starts_with('{') {
        return None;
    }
    Some(parse_object(rest).map(|body| Operation {
        name: name.to_string(),
        body,
    }))
}

/// One JSON object, with an optional closing semicolon.
pub(crate) fn parse_object(text: &str) -> Result<Map<String, Value>, StoreError> {
    let text = text.trim().trim_end_matches(';').trim_end();
    match parse_json(text) {
        Ok(Value::Object(body)) => Ok(body),
        Ok(_) => Err(StoreError::Failed("expected a JSON object".into())),
        Err(error) => Err(StoreError::Failed(format!(
            "the JSON is not valid: {error}"
        ))),
    }
}

/// `statement` from its first line that is not blank or a comment.
pub(crate) fn skip_line_comments(statement: &str) -> &str {
    let mut text = statement.trim_start();
    while text.starts_with("--") || text.starts_with("//") {
        text = match text.find('\n') {
            Some(end) => text[end..].trim_start(),
            None => "",
        };
    }
    text
}

/// Refuse a write before anything is sent.
pub(crate) fn gate(effect: Effect, allow_writes: bool) -> Result<(), StoreError> {
    if effect == Effect::Write && !allow_writes {
        return Err(StoreError::NotAllowed(
            "this statement is not known to only read, and this connection does not allow writes"
                .into(),
        ));
    }
    Ok(())
}

/// The lexical rules a query language adds to the common ones.
#[derive(Clone, Copy, Default)]
pub(crate) struct Lexer {
    /// `\` escapes the next character inside quotes.
    pub backslash: bool,
    /// `//` starts a comment.
    pub slash_comments: bool,
    /// `$$ … $$` is a string.
    pub dollar_quotes: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Token {
    /// A bare word, upper-cased.
    Word(String),
    Quoted,
    Symbol(char),
}

impl Lexer {
    /// `None` when a quote or comment does not end, or a character could mean
    /// something this does not know.
    pub fn tokens(self, text: &str) -> Option<Vec<Token>> {
        let mut tokens = Vec::new();
        let mut rest = text;
        while let Some(first) = rest.chars().next() {
            if first.is_whitespace() {
                rest = &rest[first.len_utf8()..];
            } else if rest.starts_with("--") || (self.slash_comments && rest.starts_with("//")) {
                let end = rest.find('\n').unwrap_or(rest.len());
                // Some servers end the comment at these, so the text behind
                // one would run although it looks commented out here.
                let comment = rest[..end].strip_suffix('\r').unwrap_or(&rest[..end]);
                if comment.contains(['\r', '\u{b}', '\u{c}', '\u{85}', '\u{2028}', '\u{2029}']) {
                    return None;
                }
                rest = &rest[end..];
            } else if rest.starts_with("/*") {
                rest = &rest[2 + rest[2..].find("*/")? + 2..];
            } else if self.dollar_quotes && rest.starts_with("$$") {
                rest = &rest[2 + rest[2..].find("$$")? + 2..];
                tokens.push(Token::Quoted);
            } else if first == '\'' || first == '"' {
                rest = &rest[self.quoted_len(rest, first)?..];
                tokens.push(Token::Quoted);
            } else if first == '`' {
                return None;
            } else if first.is_alphanumeric() || first == '_' {
                let end = rest
                    .find(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .unwrap_or(rest.len());
                tokens.push(Token::Word(rest[..end].to_uppercase()));
                rest = &rest[end..];
            } else {
                tokens.push(Token::Symbol(first));
                rest = &rest[first.len_utf8()..];
            }
        }
        Some(tokens)
    }

    /// Bytes from the opening quote to just after the closing one.
    fn quoted_len(self, text: &str, quote: char) -> Option<usize> {
        let mut chars = text.char_indices().skip(1).peekable();
        while let Some((at, c)) = chars.next() {
            if self.backslash && c == '\\' {
                chars.next()?;
            } else if c == quote {
                if !self.backslash && chars.peek().is_some_and(|(_, next)| *next == quote) {
                    chars.next();
                } else {
                    return Some(at + c.len_utf8());
                }
            }
        }
        None
    }
}

/// The tokens of `text` when it is one `SELECT` and holds none of `writes`.
pub(crate) fn single_select(lexer: Lexer, text: &str, writes: &[&str]) -> Option<Vec<Token>> {
    let mut tokens = lexer.tokens(text)?;
    while tokens.last() == Some(&Token::Symbol(';')) {
        tokens.pop();
    }
    let starts_right = matches!(tokens.first(), Some(Token::Word(word)) if word == "SELECT");
    let clean = tokens.iter().all(|token| match token {
        Token::Word(word) => !writes.contains(&word.as_str()),
        Token::Symbol(symbol) => *symbol != ';',
        Token::Quoted => true,
    });
    (starts_right && clean).then_some(tokens)
}

/// Whether one of `names` is called as a function.
pub(crate) fn calls_any(tokens: &[Token], names: &[&str]) -> bool {
    tokens.windows(2).any(|pair| {
        matches!(&pair[0], Token::Word(word) if names.contains(&word.as_str()))
            && pair[1] == Token::Symbol('(')
    })
}

/// Stop waiting when `cancel` fires. A write already sent may still apply.
pub(crate) async fn until_cancelled<T>(
    cancel: &CancellationToken,
    work: impl Future<Output = Result<T, StoreError>>,
) -> Result<T, StoreError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(StoreError::Cancelled),
        result = work => result,
    }
}

/// A page cursor made of JSON.
pub(crate) fn read_cursor(page: Option<&str>) -> Result<Option<Map<String, Value>>, StoreError> {
    match page {
        None => Ok(None),
        Some(text) => match parse_json(text) {
            Ok(Value::Object(cursor)) => Ok(Some(cursor)),
            _ => Err(StoreError::Failed("the page cursor is not valid".into())),
        },
    }
}

/// A host on this machine or a private network, where emulators run.
pub(crate) fn is_local_host(host: &str) -> bool {
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if let Ok(address) = host.parse::<IpAddr>() {
        return match address {
            IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
            IpAddr::V6(v6) => v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00,
        };
    }
    !host.is_empty()
        && (!host.contains('.')
            || [".localhost", ".local", ".internal", ".test"]
                .iter()
                .any(|suffix| host.ends_with(suffix)))
}

/// Where a profile points: scheme, bare host and port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    pub https: bool,
    pub host: String,
    pub port: u16,
}

impl Origin {
    /// Read `profile.server`, a host name or a URL without a path. A scheme or
    /// port in it wins over the profile's own settings.
    pub fn of(profile: &ConnectionProfile, default_port: u16) -> Result<Self, StoreError> {
        let server = profile.server.trim();
        let tls = profile.effective_tls_mode() != TlsMode::Disable;
        let text = if server.contains("://") {
            server.to_string()
        } else {
            let bare_v6 = server.parse::<std::net::Ipv6Addr>().is_ok();
            let scheme = if tls { "https" } else { "http" };
            if bare_v6 {
                format!("{scheme}://[{server}]")
            } else {
                format!("{scheme}://{server}")
            }
        };
        let bad = || StoreError::Failed(format!("\"{server}\" is not a host name or address"));
        let url = Url::parse(&text).map_err(|_| bad())?;
        let plain = url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/"
            && url.query().is_none()
            && url.fragment().is_none();
        if !plain || !matches!(url.scheme(), "http" | "https") {
            return Err(StoreError::Failed(
                "enter only the host name or address, without a path, user name or key".into(),
            ));
        }
        // The URL library leaves out a port that is the scheme's own.
        let port = typed_port(server)
            .or((profile.port != 0).then_some(profile.port))
            .unwrap_or(default_port);
        Ok(Self {
            https: url.scheme() == "https",
            host: url.host_str().ok_or_else(bad)?.to_ascii_lowercase(),
            port,
        })
    }

    pub fn cloud(host: impl Into<String>) -> Self {
        Self {
            https: true,
            host: host.into(),
            port: 443,
        }
    }

    pub fn url(&self) -> Result<Url, StoreError> {
        let scheme = if self.https { "https" } else { "http" };
        Url::parse(&format!("{scheme}://{}:{}/", self.host, self.port))
            .map_err(|error| StoreError::Failed(format!("the address is not valid: {error}")))
    }
}

/// The port written in a server field, also when it is the scheme's own.
fn typed_port(server: &str) -> Option<u16> {
    let authority = server
        .split_once("://")
        .map_or(server, |(_, rest)| rest)
        .trim_end_matches('/');
    if authority.parse::<std::net::Ipv6Addr>().is_ok() {
        return None;
    }
    authority.rsplit_once(':')?.1.parse().ok()
}

/// `origin` as it is dialed at `endpoint`, the server itself or the local end
/// of a tunnel to it.
fn dialed_at(origin: &Origin, server: &str, endpoint: &(String, u16)) -> Origin {
    let (host, port) = endpoint;
    let mut dialed = origin.clone();
    // A tunnel to 127.0.0.1 on the far side differs only in its port.
    dialed.port = *port;
    // An address is never looked up, so it cannot be redirected.
    if !server.eq_ignore_ascii_case(host) && server.parse::<IpAddr>().is_ok() {
        dialed.host = host.clone();
    }
    dialed
}

/// One HTTP request, before credentials are added.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Call {
    pub method: Method,
    /// Raw path segments; each is escaped when the URL is built.
    pub path: Vec<String>,
    pub query: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

impl Call {
    pub fn new<S: Into<String>>(method: Method, path: impl IntoIterator<Item = S>) -> Self {
        Self {
            method,
            path: path.into_iter().map(Into::into).collect(),
            query: Vec::new(),
            headers: Vec::new(),
            body: None,
        }
    }

    pub fn json(mut self, body: &Value) -> Self {
        self.headers
            .push(("content-type".into(), "application/json".into()));
        self.body = Some(json_text(body));
        self
    }

    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        self.headers.push((name.to_string(), value.into()));
        self
    }

    pub fn query(mut self, name: &str, value: impl Into<String>) -> Self {
        self.query.push((name.to_string(), value.into()));
        self
    }

    pub fn url(&self, origin: &Origin) -> Result<Url, StoreError> {
        let mut url = origin.url()?;
        // The URL library drops these, which would address something else.
        if self
            .path
            .iter()
            .any(|part| part.is_empty() || part == "." || part == "..")
        {
            return Err(StoreError::NotAllowed(
                "a name in the request is empty, \".\" or \"..\"".into(),
            ));
        }
        if !self.path.is_empty() {
            url.path_segments_mut()
                .map_err(|()| StoreError::Failed("the address is not valid".into()))?
                .pop_if_empty()
                .extend(&self.path);
        }
        if !self.query.is_empty() {
            url.query_pairs_mut().extend_pairs(&self.query);
        }
        Ok(url)
    }
}

pub(crate) struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: String,
}

impl Reply {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .filter(|value| !value.is_empty())
    }

    pub fn json(&self) -> Result<Value, StoreError> {
        parse_json(&self.body)
            .map_err(|error| StoreError::Unclear(format!("the reply is not valid JSON: {error}")))
    }
}

/// The failure for an HTTP status whose body adds nothing more exact.
pub(crate) fn status_error(status: u16, message: String) -> StoreError {
    match status {
        401 => StoreError::SignIn(message),
        404 => StoreError::NotFound(message),
        429 => StoreError::Throttled(message),
        status if unclear(status) => StoreError::Unclear(message),
        _ => StoreError::Failed(message),
    }
}

/// Whether the server, or a proxy before it, gave up without saying what
/// became of the request.
pub(crate) fn unclear(status: u16) -> bool {
    status == 408 || status >= 500
}

/// The start of an error body, for services that answer in plain text.
pub(crate) fn plain_message(status: u16, body: &str) -> String {
    let text: String = body.trim().chars().take(500).collect();
    if text.is_empty() {
        format!("the server answered with status {status}")
    } else {
        format!("{text} (status {status})")
    }
}

const MAX_REPLY_BYTES: usize = 64 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);

type Dialed = ((String, u16), reqwest::Client);

/// Requests to one origin, through the connection's tunnel when it has one.
/// Redirects are never followed: one would carry the credential elsewhere.
pub(crate) struct Http {
    origin: Origin,
    profile: ConnectionProfile,
    /// The connection's own server, whose tunnel leads to the origin too.
    entry: ConnectionProfile,
    client: Mutex<Option<Dialed>>,
}

impl Http {
    /// `credential` says a real secret will be sent. It then goes only over
    /// verified TLS, or to a local host.
    pub fn new(
        profile: &ConnectionProfile,
        origin: Origin,
        credential: bool,
    ) -> Result<Self, StoreError> {
        if credential && !is_local_host(&origin.host) {
            if !origin.https {
                return Err(StoreError::NotAllowed(format!(
                    "SQLly does not send a key to {} without TLS",
                    origin.host
                )));
            }
            // Without the name check any certificate of a public CA passes.
            if matches!(
                profile.effective_tls_mode(),
                TlsMode::Require | TlsMode::VerifyCa
            ) {
                return Err(StoreError::NotAllowed(format!(
                    "SQLly does not send a key to {} without checking its certificate and host name; choose full verification, with its CA file if it has its own",
                    origin.host
                )));
            }
        }
        let mut profile = profile.clone();
        profile.server = origin.host.trim_matches(['[', ']']).to_string();
        profile.port = origin.port;
        Ok(Self {
            origin,
            entry: profile.clone(),
            profile,
            client: Mutex::new(None),
        })
    }

    /// Requests to another host of the same service. A tunnel is kept per
    /// connection and port, so the host needs a forward of its own.
    pub fn beside(&self, origin: Origin, credential: bool) -> Result<Self, StoreError> {
        let mut other = Self::new(&self.profile, origin, credential)?;
        other.entry = self.entry.clone();
        Ok(other)
    }

    async fn endpoint(&self) -> Result<(String, u16), StoreError> {
        TunnelManager::global()
            .endpoint_for_node(&self.entry, &self.profile.server, self.profile.port)
            .await
            .map_err(|error| StoreError::Failed(error.to_string()))
    }

    pub fn origin(&self) -> &Origin {
        &self.origin
    }

    async fn client(&self) -> Result<reqwest::Client, StoreError> {
        // Asked every time, since a dropped tunnel comes back on another port.
        let dialed = self.endpoint().await?;
        let mut held = self.client.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some((endpoint, client)) = held.as_ref()
            && *endpoint == dialed
        {
            return Ok(client.clone());
        }
        let client = self.build(&dialed.0, dialed.1)?;
        *held = Some((dialed, client.clone()));
        Ok(client)
    }

    fn build(&self, host: &str, port: u16) -> Result<reqwest::Client, StoreError> {
        let mode = match self.profile.effective_tls_mode() {
            TlsMode::Disable | TlsMode::Legacy => TlsMode::VerifyFull,
            explicit => explicit,
        };
        let tls = sqlly_engines::pg::rustls_config(&self.profile, mode)
            .map_err(|error| StoreError::Failed(error.to_string()))?;
        let mut builder = reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .user_agent("SQLLY")
            .connect_timeout(self.profile.timeout())
            .timeout(self.profile.statement_timeout().unwrap_or(REQUEST_TIMEOUT))
            .redirect(reqwest::redirect::Policy::none());
        if is_local_host(&self.origin.host) {
            builder = builder.no_proxy();
        }
        // Behind a tunnel, keep the server's own name for TLS and signing and
        // only point it at the local end.
        if let Some(name) = server_name_behind_tunnel(&self.profile, host) {
            let local: IpAddr = host.parse().map_err(|_| {
                StoreError::Failed(format!("the tunnel's local address {host} is not usable"))
            })?;
            builder = builder
                .no_proxy()
                .resolve(name, SocketAddr::new(local, port));
        }
        builder
            .build()
            .map_err(|error| StoreError::Failed(format!("cannot build the HTTP client: {error}")))
    }

    /// The origin requests are addressed to: the server's name, on the
    /// tunnel's port when there is one.
    pub async fn dialed_origin(&self) -> Result<Origin, StoreError> {
        let endpoint = self.endpoint().await?;
        Ok(dialed_at(&self.origin, &self.profile.server, &endpoint))
    }

    pub async fn send(&self, call: Call) -> Result<Reply, StoreError> {
        let url = call.url(&self.dialed_origin().await?)?;
        self.send_to(url, call).await
    }

    /// Send `call` to `url`, which the caller built from this client's origin.
    pub async fn send_to(&self, url: Url, call: Call) -> Result<Reply, StoreError> {
        let mut request = self.client().await?.request(call.method, url);
        for (name, value) in &call.headers {
            request = request.header(name, value);
        }
        if let Some(body) = call.body {
            request = request.body(body);
        }
        let mut response = request.send().await.map_err(|e| self.unreachable(e))?;
        let status = response.status().as_u16();
        let headers = response.headers().clone();
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| self.unreachable(e))? {
            if body.len() + chunk.len() > MAX_REPLY_BYTES {
                return Err(StoreError::Unclear(
                    "the reply is larger than 64 MB; ask for fewer documents".into(),
                ));
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Reply {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    fn unreachable(&self, error: reqwest::Error) -> StoreError {
        // Only then is it certain that nothing was sent.
        let unsent = error.is_connect() || error.is_builder();
        let timed_out = error.is_timeout();
        let error = error.without_url();
        let host = &self.origin.host;
        let mut text = if unsent {
            format!("cannot reach {host}: {error}")
        } else {
            format!("no complete answer from {host}: {error}")
        };
        let mut source = error.source();
        while let Some(cause) = source {
            text.push_str(&format!(": {cause}"));
            source = cause.source();
        }
        if unsent {
            StoreError::Failed(text)
        } else if timed_out {
            StoreError::Unclear(text)
        } else {
            StoreError::Lost(text)
        }
    }
}

/// A credential that never prints itself.
#[derive(Clone)]
pub(crate) struct Secret(Arc<str>);

impl Secret {
    pub fn new(text: &str) -> Self {
        Self(Arc::from(text))
    }

    pub fn reveal(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(hidden)")
    }
}

/// The password given to `open`, when it is not blank.
pub(crate) fn secret(password: Option<&str>) -> Option<Secret> {
    password
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(Secret::new)
}

#[cfg(test)]
pub(crate) fn test_profile(server: &str, user: &str) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "test",
        server,
        user,
        sqlly_core::SecretRef::empty_in_memory(),
    );
    profile.port = 0;
    profile
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn numbers_keep_every_digit_both_ways() {
        let text = r#"{"a":12345678901234567890123,"b":0.1234567890123456789,"c":1.50,"d":18446744073709551615,"e":-0.0,"s":"99999999999999999999999 \" 1e999","f":[1e400]}"#;
        let value = parse_json(text).unwrap();
        assert_eq!(exact_number(&value["a"]), Some("12345678901234567890123"));
        assert_eq!(exact_number(&value["b"]), Some("0.1234567890123456789"));
        assert_eq!(value["c"], json!(1.5));
        assert_eq!(value["d"], json!(u64::MAX));
        assert_eq!(value["s"], json!("99999999999999999999999 \" 1e999"));
        assert_eq!(exact_number(&value["f"][0]), Some("1e400"));
        let back = json_text(&value);
        assert!(back.contains(":12345678901234567890123"));
        assert!(back.contains(":0.1234567890123456789"));
        assert!(back.contains("[1e400]"));
    }

    #[test]
    fn ordinary_doubles_stay_numbers() {
        for token in [
            "0.1",
            "0.30000000000000004",
            "1E+10",
            "-2.5e-7",
            "100",
            "7.0",
        ] {
            assert!(exact_number(&number_value(token)).is_none(), "{token}");
        }
        assert_eq!(number_value("1,5"), json!({ NUMBER_TAG: "1,5" }));
        assert_eq!(exact_number(&json!({ NUMBER_TAG: "drop" })), None);
    }

    #[test]
    fn operations_are_told_apart_from_sql() {
        let operation = parse_operation("-- all songs\nScan {\"TableName\":\"Music\"};")
            .unwrap()
            .unwrap();
        assert_eq!(operation.name, "Scan");
        assert_eq!(operation.body["TableName"], "Music");
        assert!(parse_operation("SELECT * FROM \"Music\"").is_none());
        assert!(parse_operation("select {\"id\": c.id} FROM c").is_none());
        assert!(parse_operation("INSERT INTO \"T\" VALUE {'a':1}").is_none());
        assert!(parse_operation("Scan {\"TableName\":").unwrap().is_err());
    }

    #[test]
    fn select_proof_sees_through_quotes_and_comments() {
        let lexer = Lexer::default();
        let writes = ["DELETE"];
        assert!(single_select(lexer, "select 'a; delete' from t;", &writes).is_some());
        assert!(single_select(lexer, "/* x */ SELECT 1 -- delete", &writes).is_some());
        assert!(single_select(lexer, "SELECT 1; DELETE FROM t", &writes).is_none());
        assert!(single_select(lexer, "SELECT 'it''s' ; SELECT 2", &writes).is_none());
        assert!(single_select(lexer, "SELECT 'open", &writes).is_none());
        assert!(single_select(lexer, "SELECT /* open", &writes).is_none());
        assert!(single_select(lexer, "-- SELECT\nDELETE FROM t", &writes).is_none());
        let slashes = Lexer {
            backslash: true,
            ..Lexer::default()
        };
        assert!(single_select(slashes, r"SELECT '\'; DELETE' ", &writes).is_some());
    }

    #[test]
    fn local_hosts() {
        for host in [
            "localhost",
            "127.0.0.1",
            "[::1]",
            "192.168.1.5",
            "dynamodb",
            "host.docker.internal",
        ] {
            assert!(is_local_host(host), "{host}");
        }
        for host in [
            "192.0.2.1",
            "dynamodb.us-east-1.amazonaws.co",
            "localhost.evil.com",
            "",
        ] {
            assert!(!is_local_host(host), "{host}");
        }
    }

    #[test]
    fn origins_come_from_hosts_and_urls() {
        let mut profile = test_profile("http://localhost:8000", "");
        let origin = Origin::of(&profile, 443).unwrap();
        assert_eq!((origin.https, origin.port), (false, 8000));
        profile.server = "example.com".into();
        profile.port = 6333;
        let origin = Origin::of(&profile, 443).unwrap();
        assert_eq!((origin.https, origin.port), (true, 6333));
        for (server, port) in [
            ("https://example.com:443", 443),
            ("https://example.com:443/", 443),
            ("http://localhost:80", 80),
            ("https://[::1]:443", 443),
            ("https://[::1]", 6333),
            ("::1", 6333),
        ] {
            profile.server = server.into();
            assert_eq!(Origin::of(&profile, 9).unwrap().port, port, "{server}");
        }
        for bad in ["https://key@example.com", "example.com/path", "ftp://x", ""] {
            profile.server = bad.into();
            assert!(Origin::of(&profile, 443).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_tunnel_is_used_whatever_the_server_is_called() {
        let end = ("127.0.0.1".to_string(), 50123);
        let dialed = |host: &str| {
            let origin = Origin {
                https: false,
                host: host.into(),
                port: 6333,
            };
            let dialed = dialed_at(&origin, host, &end);
            (dialed.host, dialed.port)
        };
        // The server is the far machine itself, not this one.
        assert_eq!(dialed("127.0.0.1"), ("127.0.0.1".into(), 50123));
        assert_eq!(dialed("10.0.0.5"), ("127.0.0.1".into(), 50123));
        assert_eq!(dialed("qdrant.corp"), ("qdrant.corp".into(), 50123));
    }

    #[test]
    fn a_second_host_does_not_share_the_first_ones_forward() {
        let first = Http::new(
            &test_profile("", ""),
            Origin::cloud("api.example.com"),
            true,
        )
        .unwrap();
        let second = first
            .beside(Origin::cloud("index.example.com"), true)
            .unwrap();
        assert_eq!(second.profile.server, "index.example.com");
        assert_eq!(second.entry.server, "api.example.com");
        assert_eq!(second.entry.id, first.entry.id);
    }

    #[test]
    fn a_name_cannot_leave_its_place_in_the_path() {
        let origin = Origin::cloud("example.com");
        let url = Call::new(Method::GET, ["docs", "a/b?c#d e"])
            .url(&origin)
            .unwrap();
        assert_eq!(url.as_str(), "https://example.com/docs/a%2Fb%3Fc%23d%20e");
        for name in ["..", ".", ""] {
            assert!(Call::new(Method::GET, ["docs", name]).url(&origin).is_err());
        }
    }

    #[test]
    fn a_key_needs_checked_tls() {
        let mut profile = test_profile("db.example.com", "");
        let mut origin = Origin::cloud("db.example.com");
        assert!(Http::new(&profile, origin.clone(), true).is_ok());
        profile.trust_server_certificate = true;
        assert!(Http::new(&profile, origin.clone(), true).is_err());
        profile.trust_server_certificate = false;
        profile.tls_mode = TlsMode::VerifyCa;
        assert!(Http::new(&profile, origin.clone(), true).is_err());
        profile.tls_mode = TlsMode::Legacy;
        origin.https = false;
        assert!(Http::new(&profile, origin.clone(), true).is_err());
        assert!(Http::new(&profile, origin, false).is_ok());
        assert_eq!(format!("{:?}", Secret::new("k")), "Secret(hidden)");
    }
}
