//! HTTP/1.1 to a report server, on connections held here.
//!
//! NTLM signs in a TCP connection rather than a request, so the handshake and
//! the request it is for must share one. Redirects are never followed: a
//! redirect could carry a sign-in to another host.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use bytes::{Bytes, BytesMut};
use http_body_util::{BodyExt as _, Full};
use hyper::client::conn::http1::SendRequest;
use hyper::header::{
    ACCEPT, ACCEPT_LANGUAGE, AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, HOST, HeaderMap,
    HeaderName, HeaderValue, LOCATION, SET_COOKIE, USER_AGENT, WWW_AUTHENTICATE,
};
use hyper::{Method, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls_pki_types::pem::PemObject as _;
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use sha2::{Digest, Sha256, Sha384, Sha512};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use url::Url;

use crate::error::{Result, SsrsError};
use crate::ntlm::{self, Account, Entropy};
use crate::say;
use crate::secret::Secret;
use crate::xml::MAX_RESPONSE_BYTES;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
/// Power BI files can be gigabytes and the server unpacks them on arrival.
pub const TRANSFER_TIMEOUT: Duration = Duration::from_secs(3600);
/// The most one downloaded item may weigh.
pub const MAX_CONTENT_BYTES: usize = 2 * 1024 * 1024 * 1024;
/// Connections per server, each signed in on its own.
const LANES: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Auth {
    Anonymous,
    Basic {
        user: String,
        password: Secret,
    },
    /// NTLM messages, under whichever of NTLM and Negotiate the server offers.
    Windows(Account),
}

impl Auth {
    fn scheme(&self) -> Option<&'static str> {
        match self {
            Self::Anonymous => None,
            Self::Basic { .. } => Some("Basic"),
            Self::Windows(_) => Some("NTLM"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TlsOptions {
    /// Extra root certificates (PEM), beside the ones the OS trusts.
    pub ca_file: Option<PathBuf>,
    /// The user turned certificate checks off for this server.
    pub accept_any_certificate: bool,
}

pub struct Request<'a> {
    pub method: Method,
    pub url: Url,
    pub headers: Vec<(&'static str, String)>,
    pub content_type: Option<&'a str>,
    pub body: Bytes,
    pub timeout: Duration,
    pub max_response: usize,
}

impl<'a> Request<'a> {
    pub fn new(method: Method, url: Url) -> Self {
        Self {
            method,
            url,
            headers: Vec::new(),
            content_type: None,
            body: Bytes::new(),
            timeout: REQUEST_TIMEOUT,
            max_response: MAX_RESPONSE_BYTES,
        }
    }

    pub fn body(mut self, content_type: &'a str, body: Bytes) -> Self {
        self.content_type = Some(content_type);
        self.body = body;
        self
    }

    pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((name, value.into()));
        self
    }

    pub fn transfer(mut self) -> Self {
        self.timeout = TRANSFER_TIMEOUT;
        self.max_response = MAX_CONTENT_BYTES;
        self
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

struct Connection {
    sender: SendRequest<Full<Bytes>>,
    driver: tokio::task::JoinHandle<()>,
    certificate_hash: Option<Vec<u8>>,
    signed_in: bool,
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

/// One server origin: scheme, host and port.
pub struct Transport {
    origin: Url,
    auth: Auth,
    tls: Option<Arc<rustls::ClientConfig>>,
    lanes: Vec<Mutex<Option<Connection>>>,
    next_lane: AtomicUsize,
    cookies: std::sync::Mutex<Vec<(String, String)>>,
}

impl fmt::Debug for Transport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Transport({})", self.origin)
    }
}

impl Transport {
    /// `allow_plain_auth` is the user's answer for this server about sending a
    /// sign-in without TLS.
    pub fn new(origin: &Url, auth: Auth, tls: &TlsOptions, allow_plain_auth: bool) -> Result<Self> {
        let config = match origin.scheme() {
            "https" => Some(Arc::new(tls_config(tls)?)),
            "http" => {
                if let Some(scheme) = auth.scheme()
                    && !allow_plain_auth
                {
                    return Err(SsrsError::InsecureAuth { scheme });
                }
                None
            }
            other => {
                return Err(SsrsError::Invalid(say!(
                    "errors.address_scheme",
                    "{scheme}:// addresses are not supported; use https:// or http://",
                    scheme = other
                )));
            }
        };
        if origin.host_str().is_none() {
            return Err(SsrsError::Invalid(say!(
                "errors.address_no_host",
                "the address has no server name"
            )));
        }
        Ok(Self {
            origin: origin.clone(),
            auth,
            tls: config,
            lanes: (0..LANES).map(|_| Mutex::new(None)).collect(),
            next_lane: AtomicUsize::new(0),
            cookies: std::sync::Mutex::new(Vec::new()),
        })
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        self.cookies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
    }

    pub async fn send(&self, request: Request<'_>) -> Result<Response> {
        let same_origin = request.url.origin() == self.origin.origin();
        if !same_origin {
            return Err(SsrsError::Invalid(say!(
                "errors.other_server",
                "the request is for another server than the connection"
            )));
        }
        let timeout = request.timeout;
        tokio::time::timeout(timeout, self.send_on_lane(&request))
            .await
            .map_err(|_| {
                SsrsError::Connection(format!("no answer within {} seconds", timeout.as_secs()))
            })?
    }

    async fn send_on_lane(&self, request: &Request<'_>) -> Result<Response> {
        let mut lane = match self.lanes.iter().find_map(|l| l.try_lock().ok()) {
            Some(lane) => lane,
            None => {
                let i = self.next_lane.fetch_add(1, Ordering::Relaxed) % self.lanes.len();
                self.lanes[i].lock().await
            }
        };
        // Taken out so that a dropped or failed request never leaves a half
        // used connection for the next one.
        let reused = lane.as_ref().is_some_and(|c| !c.sender.is_closed());
        let mut connection = match lane.take().filter(|c| !c.sender.is_closed()) {
            Some(connection) => connection,
            None => self.connect().await?,
        };
        let result = match self.exchange(&mut connection, request).await {
            // The server closed an idle connection just as it was picked up.
            // Only a request that changes nothing is safe to send twice.
            Err(SsrsError::Connection(_)) if reused && request.method == Method::GET => {
                connection = self.connect().await?;
                self.exchange(&mut connection, request).await
            }
            other => other,
        };
        if result.is_ok() {
            *lane = Some(connection);
        }
        result
    }

    async fn exchange(
        &self,
        connection: &mut Connection,
        request: &Request<'_>,
    ) -> Result<Response> {
        match &self.auth {
            Auth::Anonymous => {
                let response = self.round_trip(connection, request, None, true).await?;
                self.check_unauthorized(response)
            }
            Auth::Basic { user, password } => {
                let token = BASE64.encode(format!("{user}:{}", password.expose()));
                let header = Some(format!("Basic {token}"));
                let response = self.round_trip(connection, request, header, true).await?;
                self.check_unauthorized(response)
            }
            Auth::Windows(account) => {
                if connection.signed_in {
                    let response = self.round_trip(connection, request, None, true).await?;
                    if response.status != StatusCode::UNAUTHORIZED {
                        return Ok(response);
                    }
                    connection.signed_in = false;
                }
                self.sign_in(connection, request, account).await
            }
        }
    }

    fn check_unauthorized(&self, response: Response) -> Result<Response> {
        if response.status != StatusCode::UNAUTHORIZED {
            return Ok(response);
        }
        let offered = offered_schemes(&response.headers);
        let used = self.auth.scheme().unwrap_or("no");
        Err(SsrsError::Unauthorized(
            if self
                .auth
                .scheme()
                .is_some_and(|s| offered.iter().any(|o| o.eq_ignore_ascii_case(s)))
            {
                say!(
                    "errors.check_password",
                    "check the account name and password"
                )
            } else {
                say!(
                    "errors.other_sign_in",
                    "{used} sign-in was sent, but the server offers: {offered}",
                    used = used,
                    offered = offered.join(", ")
                )
            },
        ))
    }

    async fn sign_in(
        &self,
        connection: &mut Connection,
        request: &Request<'_>,
        account: &Account,
    ) -> Result<Response> {
        let hello = ntlm::negotiate();
        let mut scheme = "NTLM";
        let mut response = self
            .round_trip(connection, request, Some(token(scheme, &hello)), false)
            .await?;
        if response.status != StatusCode::UNAUTHORIZED {
            // Anonymous access, or a sign-in page.
            return self
                .repeat_without_sign_in(connection, request, response)
                .await;
        }
        if challenge_from(&response.headers, scheme).is_none() {
            let offered = offered_schemes(&response.headers);
            if !offered.iter().any(|o| o.eq_ignore_ascii_case("Negotiate")) {
                return Err(SsrsError::Unauthorized(if offered.is_empty() {
                    say!(
                        "errors.no_sign_in_offered",
                        "the server does not offer any sign-in SQLly knows"
                    )
                } else {
                    say!(
                        "errors.no_windows_sign_in",
                        "the server does not offer Windows sign-in, only {offered}",
                        offered = offered.join(", ")
                    )
                }));
            }
            scheme = "Negotiate";
            if connection.sender.is_closed() {
                *connection = self.connect().await?;
            }
            response = self
                .round_trip(connection, request, Some(token(scheme, &hello)), false)
                .await?;
        }
        let challenge = challenge_from(&response.headers, scheme)
            .filter(|c| c.starts_with(ntlm::SIGNATURE))
            .ok_or_else(|| {
                SsrsError::Unauthorized(
                    say!("errors.only_kerberos", "the server accepts only Kerberos tickets, which SQLly cannot use yet. Turn on NTLM for the report server, or Basic over https"),
                )
            })?;
        let host = self.origin.host_str().unwrap_or_default();
        let answer = ntlm::authenticate(
            account,
            &hello,
            &challenge,
            host,
            connection.certificate_hash.as_deref(),
            Entropy::fresh(),
        )?;
        let response = self
            .round_trip(connection, request, Some(token(scheme, &answer)), true)
            .await?;
        if response.status == StatusCode::UNAUTHORIZED {
            return Err(SsrsError::Unauthorized(say!(
                "errors.check_domain_password",
                "check the account name and password. Domain accounts are written DOMAIN\\name"
            )));
        }
        connection.signed_in = true;
        Ok(response)
    }

    /// The first handshake message went out without the body.
    async fn repeat_without_sign_in(
        &self,
        connection: &mut Connection,
        request: &Request<'_>,
        first: Response,
    ) -> Result<Response> {
        if request.method == Method::GET {
            return Ok(first);
        }
        if connection.sender.is_closed() {
            *connection = self.connect().await?;
        }
        self.round_trip(connection, request, None, true).await
    }

    async fn round_trip(
        &self,
        connection: &mut Connection,
        request: &Request<'_>,
        authorization: Option<String>,
        with_body: bool,
    ) -> Result<Response> {
        let url = &request.url;
        let target = match url.query() {
            Some(query) => format!("{}?{query}", url.path()),
            None => url.path().to_owned(),
        };
        let host = match url.port() {
            Some(port) => format!("{}:{port}", url.host_str().unwrap_or_default()),
            None => url.host_str().unwrap_or_default().to_owned(),
        };
        let mut builder = hyper::Request::builder()
            .method(request.method.clone())
            .uri(target)
            .header(HOST, host)
            .header(USER_AGENT, "SQLly")
            // Dates and numbers in parameter defaults are written and read in
            // the language of the request, or else in that of the server's
            // Windows. Without this, 4 March on one server is 3 April on another.
            .header(ACCEPT_LANGUAGE, "en-US");
        if !request
            .headers
            .iter()
            .any(|(n, _)| n.eq_ignore_ascii_case("accept"))
        {
            builder = builder.header(ACCEPT, "*/*");
        }
        for (name, value) in &request.headers {
            builder = builder.header(HeaderName::from_static(name), value);
        }
        if let Some(content_type) = request.content_type {
            builder = builder.header(CONTENT_TYPE, content_type);
        }
        if let Some(authorization) = authorization {
            let mut value = HeaderValue::from_str(&authorization).map_err(|_| {
                SsrsError::Invalid(say!(
                    "errors.sign_in_unsendable",
                    "the sign-in cannot be sent"
                ))
            })?;
            value.set_sensitive(true);
            builder = builder.header(AUTHORIZATION, value);
        }
        let cookies: Vec<String> = self
            .cookies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(n, v)| format!("{n}={v}"))
            .collect();
        if !cookies.is_empty() {
            builder = builder.header(COOKIE, cookies.join("; "));
        }
        let body = if with_body {
            request.body.clone()
        } else {
            Bytes::new()
        };
        if body.is_empty() && request.method != Method::GET {
            // Left out otherwise, and Windows refuses a POST without a length.
            builder = builder.header(CONTENT_LENGTH, 0);
        }
        let message = builder.body(Full::new(body)).map_err(|e| {
            SsrsError::Invalid(say!(
                "errors.request_unbuildable",
                "the request cannot be built: {detail}",
                detail = e.to_string()
            ))
        })?;

        let lost = |e: hyper::Error| SsrsError::Connection(describe(&e));
        connection.sender.ready().await.map_err(lost)?;
        let response = connection
            .sender
            .send_request(message)
            .await
            .map_err(lost)?;
        let (parts, mut body) = response.into_parts();
        let mut collected = BytesMut::new();
        while let Some(frame) = body.frame().await {
            if let Ok(data) = frame.map_err(lost)?.into_data() {
                if collected.len() + data.len() > request.max_response {
                    return Err(SsrsError::Protocol(format!(
                        "the answer is larger than {} MB",
                        request.max_response / (1024 * 1024)
                    )));
                }
                collected.extend_from_slice(&data);
            }
        }
        self.keep_cookies(&parts.headers);
        Ok(Response {
            status: parts.status,
            headers: parts.headers,
            body: collected.freeze(),
        })
    }

    fn keep_cookies(&self, headers: &HeaderMap) {
        let mut cookies = self.cookies.lock().unwrap_or_else(|e| e.into_inner());
        for value in headers.get_all(SET_COOKIE) {
            if let Some((name, value)) = value
                .to_str()
                .ok()
                .and_then(|v| v.split(';').next())
                .and_then(|v| v.split_once('='))
            {
                let (name, value) = (name.trim().to_owned(), value.trim().to_owned());
                cookies.retain(|(n, _)| *n != name);
                if cookies.len() < 50 {
                    cookies.push((name, value));
                }
            }
        }
    }

    async fn connect(&self) -> Result<Connection> {
        let host = self.origin.host_str().unwrap_or_default();
        let port = self.origin.port_or_known_default().unwrap_or(80);
        let address = (host.trim_start_matches('[').trim_end_matches(']'), port);
        let connect = async {
            let tcp = TcpStream::connect(address)
                .await
                .map_err(|e| SsrsError::Connection(format!("{host}:{port}: {e}")))?;
            let _ = tcp.set_nodelay(true);
            let Some(config) = &self.tls else {
                return handshake(TokioIo::new(tcp), None).await;
            };
            let name = ServerName::try_from(address.0.to_owned()).map_err(|_| {
                SsrsError::Invalid(say!(
                    "errors.server_name",
                    "{host} is not a valid server name",
                    host = host
                ))
            })?;
            let stream = tokio_rustls::TlsConnector::from(config.clone())
                .connect(name, tcp)
                .await
                .map_err(|e| {
                    SsrsError::Connection(format!(
                        "the secure connection to {host} failed: {e}. If the server uses a company certificate, name its CA file"
                    ))
                })?;
            let hash = stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| certificate_hash(c));
            handshake(TokioIo::new(stream), hash).await
        };
        tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| {
                SsrsError::Connection(format!(
                    "{host}:{port} did not answer within {} seconds",
                    CONNECT_TIMEOUT.as_secs()
                ))
            })?
    }
}

async fn handshake<S>(io: S, certificate_hash: Option<Vec<u8>>) -> Result<Connection>
where
    S: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let (sender, connection) = hyper::client::conn::http1::handshake(io)
        .await
        .map_err(|e| SsrsError::Connection(describe(&e)))?;
    let driver = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(Connection {
        sender,
        driver,
        certificate_hash,
        signed_in: false,
    })
}

fn describe(error: &hyper::Error) -> String {
    use std::error::Error as _;
    match error.source() {
        Some(source) => format!("{error}: {source}"),
        None => error.to_string(),
    }
}

fn token(scheme: &str, message: &[u8]) -> String {
    format!("{scheme} {}", BASE64.encode(message))
}

fn offered_schemes(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|v| v.split_whitespace().next())
        .map(|s| s.trim_end_matches(',').to_owned())
        .collect()
}

fn challenge_from(headers: &HeaderMap, scheme: &str) -> Option<Vec<u8>> {
    headers
        .get_all(WWW_AUTHENTICATE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| {
            let (name, data) = v.trim().split_once(' ')?;
            name.eq_ignore_ascii_case(scheme)
                .then(|| BASE64.decode(data.trim()).ok())
                .flatten()
        })
}

/// Where a redirect or sign-in page wanted to go, for the message.
pub fn redirect_target(response: &Response) -> Option<String> {
    response
        .status
        .is_redirection()
        .then(|| {
            response
                .headers
                .get(LOCATION)
                .and_then(|l| l.to_str().ok())
                .map(|l| l.split('?').next().unwrap_or(l).to_owned())
        })
        .flatten()
}

fn tls_config(options: &TlsOptions) -> Result<rustls::ClientConfig> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| SsrsError::Connection(e.to_string()))?
        .dangerous();
    let verifier: Arc<dyn ServerCertVerifier> = if options.accept_any_certificate {
        Arc::new(AcceptAny(provider))
    } else {
        let roots = match &options.ca_file {
            None => Vec::new(),
            Some(file) => {
                let unreadable = |e: String| {
                    SsrsError::Invalid(say!(
                        "errors.ca_file",
                        "{file}: {detail}",
                        file = file.display().to_string(),
                        detail = e
                    ))
                };
                let roots: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(file)
                    .map_err(|e| unreadable(e.to_string()))?
                    .collect::<std::result::Result<_, _>>()
                    .map_err(|e| unreadable(e.to_string()))?;
                if roots.is_empty() {
                    return Err(unreadable("there is no certificate in the file".into()));
                }
                roots
            }
        };
        Arc::new(
            rustls_platform_verifier::Verifier::new_with_extra_roots(roots, provider)
                .map_err(|e| SsrsError::Connection(format!("certificate store: {e}")))?,
        )
    };
    Ok(builder
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth())
}

/// Used only when the user turned checks off for a server; the UI and CLI say
/// so on every use.
#[derive(Debug)]
struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Hash for channel binding (RFC 5929): the certificate's own signature hash,
/// with SHA-256 standing in for MD5 and SHA-1.
fn certificate_hash(certificate: &[u8]) -> Vec<u8> {
    // Object ids, DER encoded, of the RSA and ECDSA signature algorithms.
    const SHA384: [&[u8]; 2] = [
        &[
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c,
        ],
        &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03],
    ];
    const SHA512: [&[u8]; 2] = [
        &[
            0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d,
        ],
        &[0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04],
    ];
    let has = |ids: &[&[u8]]| {
        ids.iter()
            .any(|id| certificate.windows(id.len()).any(|w| w == *id))
    };
    if has(&SHA512) {
        Sha512::digest(certificate).to_vec()
    } else if has(&SHA384) {
        Sha384::digest(certificate).to_vec()
    } else {
        Sha256::digest(certificate).to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> Auth {
        Auth::Basic {
            user: "u".into(),
            password: Secret::new("p"),
        }
    }

    #[test]
    fn plain_http_sign_in_needs_a_yes() {
        let url = Url::parse("http://reports/").unwrap();
        for (auth, scheme) in [
            (auth(), "Basic"),
            (
                Auth::Windows(Account::parse("a", Secret::default())),
                "NTLM",
            ),
        ] {
            assert_eq!(
                Transport::new(&url, auth.clone(), &TlsOptions::default(), false).unwrap_err(),
                SsrsError::InsecureAuth { scheme }
            );
            assert!(Transport::new(&url, auth, &TlsOptions::default(), true).is_ok());
        }
        assert!(Transport::new(&url, Auth::Anonymous, &TlsOptions::default(), false).is_ok());
    }

    #[test]
    fn only_http_addresses() {
        for bad in ["ftp://x/", "file:///etc"] {
            let url = Url::parse(bad).unwrap();
            assert!(Transport::new(&url, Auth::Anonymous, &TlsOptions::default(), true).is_err());
        }
    }

    #[tokio::test]
    async fn never_sends_to_another_origin() {
        let url = Url::parse("http://reports/").unwrap();
        let transport = Transport::new(&url, auth(), &TlsOptions::default(), true).unwrap();
        let other = Request::new(Method::GET, Url::parse("http://elsewhere/").unwrap());
        assert!(matches!(
            transport.send(other).await,
            Err(SsrsError::Invalid(_))
        ));
    }

    #[test]
    fn a_ca_file_must_hold_a_certificate() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let options = TlsOptions {
            ca_file: Some(file.path().to_path_buf()),
            accept_any_certificate: false,
        };
        let url = Url::parse("https://reports/").unwrap();
        assert!(Transport::new(&url, Auth::Anonymous, &options, false).is_err());
    }
}
