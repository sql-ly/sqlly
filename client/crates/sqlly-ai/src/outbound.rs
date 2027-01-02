//! The HTTP client every feature outside the database engines uses, and the
//! one way text reaches a model.
//!
//! [`Client`] asks the offline switch for every request it starts, so a caller
//! cannot forget to. Offline, a request goes to a client that refuses to look
//! up any name, and fails with an ordinary connection error; one to this
//! computer goes there directly, past any proxy and without redirects. Model
//! requests to this computer do so online too, or a proxy would see them.
//! An AI client never follows a redirect to another address: the user agreed
//! to the one shown, and the key is meant for that one.
//!
//! [`send_to_model`] takes the finished request, so what the user is shown is
//! the body that is sent, byte for byte.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use futures::channel::{mpsc, oneshot};
pub use sqlly_lang::outbound::*;

const BLOCKED_HOST: &str = "offline-mode.invalid";
const BLOCKED_URL: &str = "https://offline-mode.invalid/";
/// Shown as the host of a question the remote engine answers.
const REMOTE_ENGINE: &str = "remote SQLly engine";
const OLLAMA_CLOUD: &str = "ollama.com";
const OLLAMA_PORT: u16 = 11434;
/// How long Ollama's answer about where a model runs is reused.
const ASK_OLLAMA_AFTER: Duration = Duration::from_secs(60);
/// Redirects followed within one address.
const MAX_REDIRECTS: usize = 5;

type Configure = dyn Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + Sync;

/// An HTTP client that belongs to one [`Feature`]. Cheap to clone.
#[derive(Clone)]
pub struct Client {
    feature: Feature,
    online: reqwest::Client,
    /// Built on the first request that must stay on this computer.
    local: Arc<OnceLock<Option<reqwest::Client>>>,
    configure: Arc<Configure>,
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("feature", &self.feature)
            .finish_non_exhaustive()
    }
}

impl Client {
    pub fn new(
        feature: Feature,
        configure: impl Fn(reqwest::ClientBuilder) -> reqwest::ClientBuilder + Send + Sync + 'static,
    ) -> reqwest::Result<Self> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        Ok(Self {
            feature,
            online: configure(builder_for(feature)).build()?,
            local: Arc::new(OnceLock::new()),
            configure: Arc::new(configure),
        })
    }

    /// The same client, connections included, for another feature.
    pub fn for_feature(&self, feature: Feature) -> Self {
        Self {
            feature,
            ..self.clone()
        }
    }

    pub fn get(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::GET, url)
    }

    pub fn post(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::POST, url)
    }

    pub fn put(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::PUT, url)
    }

    pub fn delete(&self, url: impl AsRef<str>) -> reqwest::RequestBuilder {
        self.request(reqwest::Method::DELETE, url)
    }

    /// Start a request. Send it at once: the switch is asked here.
    pub fn request(
        &self,
        method: reqwest::Method,
        url: impl AsRef<str>,
    ) -> reqwest::RequestBuilder {
        let text = url.as_ref();
        let Ok(url) = reqwest::Url::parse(text) else {
            // Nothing to contact: sending it reports the bad address.
            return self.online.request(method, text);
        };
        let host = url.host_str().unwrap_or_default();
        let to_local_model = self.feature.is_model_call() && is_this_computer(host);
        let route = match admit(self.feature, host) {
            Verdict::Send if !to_local_model => Some((&self.online, url)),
            Verdict::Send => self.local().map(|client| (client, url)),
            Verdict::SendLocal => self.local().map(|client| (client, url)),
            Verdict::Block => None,
        };
        match (route, blocked_client()) {
            (Some((client, url)), _) => client.request(method, url),
            (None, Some(client)) => client.request(method, BLOCKED_URL),
            // No scheme, so sending it fails before any connection.
            (None, None) => self.online.request(method, BLOCKED_HOST),
        }
    }

    fn local(&self) -> Option<&reqwest::Client> {
        self.local
            .get_or_init(|| {
                (self.configure)(reqwest::Client::builder())
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .ok()
            })
            .as_ref()
    }
}

/// An AI server answered that the request should go to another address.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "Not sent on: {from} redirects to {to}. SQLLY does not follow that, so no text and no key went to {to}. Enter that address in the AI settings if you trust it."
)]
pub struct Redirected {
    pub from: String,
    /// Scheme, host and port. Never the path, which could repeat a secret.
    pub to: String,
}

impl Redirected {
    /// The redirect that stopped a request, if that is why it failed.
    pub fn of(error: &reqwest::Error) -> Option<Self> {
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            if let Some(redirected) = cause.downcast_ref::<Self>() {
                return Some(redirected.clone());
            }
            source = cause.source();
        }
        None
    }
}

fn address(url: &reqwest::Url) -> String {
    url.origin().ascii_serialization()
}

/// A feature that changes the redirect rule in its own `configure` keeps it.
fn builder_for(feature: Feature) -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    if !feature.is_model_call() && feature != Feature::AiSetup {
        return builder;
    }
    builder.redirect(reqwest::redirect::Policy::custom(|attempt| {
        let (from, to) = match attempt.previous() {
            [first, ..] => (address(first), address(attempt.url())),
            [] => return attempt.stop(),
        };
        if from != to {
            attempt.error(Redirected { from, to })
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.stop()
        } else {
            attempt.follow()
        }
    }))
}

/// Fails every name lookup, so the client that holds it never connects.
struct RefuseLookups;

impl reqwest::dns::Resolve for RefuseLookups {
    fn resolve(&self, _: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async {
            let refused: Box<dyn std::error::Error + Send + Sync> =
                "offline mode is on, so SQLLY did not send this request".into();
            let answer: Result<reqwest::dns::Addrs, _> = Err(refused);
            answer
        })
    }
}

fn blocked_client() -> Option<&'static reqwest::Client> {
    static BLOCKED: OnceLock<Option<reqwest::Client>> = OnceLock::new();
    BLOCKED
        .get_or_init(|| {
            reqwest::Client::builder()
                .no_proxy()
                .dns_resolver(Arc::new(RefuseLookups))
                .build()
                .ok()
        })
        .as_ref()
}

/// Whether a request failed because offline mode stopped it.
pub fn is_blocked(error: &reqwest::Error) -> bool {
    error.url().and_then(|url| url.host_str()) == Some(BLOCKED_HOST)
}

/// What to tell the user about a failed request: that offline mode stopped
/// it, where a redirect wanted to go, or the transport's own words.
pub fn error_text(error: &reqwest::Error) -> String {
    if is_blocked(error) {
        NotSent::Offline.to_string()
    } else if let Some(redirected) = Redirected::of(error) {
        redirected.to_string()
    } else {
        error.to_string()
    }
}

/// Whether Ollama runs `model` on ollama.com and only passes the text on.
/// Its names end in `-cloud` or `:cloud`; a copy under another name is found
/// by asking Ollama.
pub fn is_ollama_cloud_model(model: &str) -> bool {
    let model = model.trim().to_ascii_lowercase();
    model.ends_with("-cloud") || model.ends_with(":cloud")
}

/// Why a model request was not sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NotSent {
    #[error("Offline mode is on, so nothing was sent. Turn it off in Privacy.")]
    Offline,
    #[error(
        "Offline mode is on, and this Ollama model runs on ollama.com. Pick a model that runs on this computer."
    )]
    OfflineCloudModel,
    #[error("Not sent: you chose not to send this request.")]
    Declined,
    #[error(
        "Not sent: Privacy is set to show model requests first, and this feature sends on its own. Allow it for this session in Privacy."
    )]
    Paused,
    #[error(
        "Not sent: the privacy setting asks to show model requests first, and there is no window to show it in."
    )]
    NoOneToAsk,
}

impl NotSent {
    const ALL: [Self; 5] = [
        Self::Offline,
        Self::OfflineCloudModel,
        Self::Declined,
        Self::Paused,
        Self::NoOneToAsk,
    ];

    /// The reason inside a provider's error, which carries it as text.
    pub fn named_in(error: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|why| error.contains(&why.to_string()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SendError {
    #[error(transparent)]
    NotSent(#[from] NotSent),
    #[error(transparent)]
    Redirected(#[from] Redirected),
    #[error(transparent)]
    Http(reqwest::Error),
}

impl From<reqwest::Error> for SendError {
    fn from(error: reqwest::Error) -> Self {
        Redirected::of(&error).map_or(Self::Http(error), Self::Redirected)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Send,
    /// Send this and later ones from the same feature to the same host.
    SendForSession,
    DontSend,
}

/// A model request waiting for the user. Dropping it means "don't send".
#[derive(Debug)]
pub struct Preview {
    pub feature: Feature,
    pub host: String,
    pub model: String,
    /// The text leaves this computer.
    pub elsewhere: bool,
    pub body: String,
    reply: oneshot::Sender<Answer>,
}

impl Preview {
    pub fn answer(self, answer: Answer) {
        let _ = self.reply.send(answer);
    }

    /// The feature stopped waiting (cancelled, or it ran out of time).
    pub fn is_abandoned(&self) -> bool {
        self.reply.is_canceled()
    }
}

/// A model request of this session with the body as sent.
#[derive(Clone, Debug)]
pub struct ModelRequest {
    pub at: SystemTime,
    pub feature: Feature,
    pub host: String,
    pub model: String,
    pub elsewhere: bool,
    pub body: Arc<str>,
    pub sent: bool,
}

/// A model request for the audit trail: where it went, never what it said.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelSend {
    pub feature: Feature,
    pub host: String,
    /// `None` when the client chooses the model itself.
    pub model: Option<String>,
    pub bytes: Option<usize>,
    /// The text leaves this computer.
    pub elsewhere: bool,
    /// Why it was not sent, for one that was held back.
    pub held_back: Option<NotSent>,
}

type SendWriter = dyn Fn(ModelSend) + Send + Sync;

static SEND_WRITER: OnceLock<Box<SendWriter>> = OnceLock::new();

/// Hand every model request to `write`, off the async threads. The audit trail
/// lives in a crate above this one, so the program that starts passes it in.
/// The first caller wins.
pub fn on_model_send(write: impl Fn(ModelSend) + Send + Sync + 'static) {
    let _ = SEND_WRITER.set(Box::new(write));
}

fn write_send(send: ModelSend) -> Option<tokio::task::JoinHandle<()>> {
    let write = SEND_WRITER.get()?;
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => Some(runtime.spawn_blocking(move || write(send))),
        Err(_) => {
            // The window's thread must not wait for the disk.
            std::thread::spawn(move || write(send));
            None
        }
    }
}

/// Bodies kept for the Privacy page. Older ones go first.
const KEPT_BYTES: usize = 8 * 1024 * 1024;

type Allowed = (Feature, String);

/// A yes that covers later requests too, and what it was given for.
#[derive(Clone, Copy, Debug)]
struct Allowance {
    mode: AiPreview,
    elsewhere: bool,
}

impl Allowance {
    /// A stricter setting chosen later asks again, and a yes to a model on
    /// this computer is none to one that passes the text on.
    fn covers(self, mode: AiPreview, elsewhere: bool) -> bool {
        strictness(self.mode) >= strictness(mode) && (self.elsewhere || !elsewhere)
    }
}

fn strictness(mode: AiPreview) -> u8 {
    match mode {
        AiPreview::Never => 0,
        AiPreview::FirstTime => 1,
        AiPreview::Elsewhere => 2,
        AiPreview::All => 3,
    }
}

#[derive(Default)]
struct Gate {
    asker: Option<mpsc::UnboundedSender<Preview>>,
    allowed: HashMap<Allowed, Allowance>,
    paused: HashSet<Allowed>,
    requests: VecDeque<ModelRequest>,
    /// Where Ollama said a model runs, by address and model.
    runs_on: HashMap<(String, String), (Instant, Option<String>)>,
}

fn gate() -> MutexGuard<'static, Gate> {
    static GATE: OnceLock<Mutex<Gate>> = OnceLock::new();
    GATE.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// The app takes the requests that wait for an answer. The last caller wins.
pub fn take_previews() -> mpsc::UnboundedReceiver<Preview> {
    let (asker, previews) = mpsc::unbounded();
    gate().asker = Some(asker);
    previews
}

impl Gate {
    fn allows(&self, key: &Allowed, mode: AiPreview, elsewhere: bool) -> bool {
        self.allowed
            .get(key)
            .is_some_and(|given| given.covers(mode, elsewhere))
    }

    fn allow(&mut self, key: Allowed, mode: AiPreview, elsewhere: bool) {
        self.paused.remove(&key);
        self.allowed.insert(key, Allowance { mode, elsewhere });
    }
}

/// Allow a feature that sends on its own for the rest of the session, or
/// until a stricter setting is chosen.
pub fn allow_for_session(feature: Feature, host: &str) {
    let mode = status().policy.ai_preview;
    gate().allow((feature, host.to_string()), mode, true);
}

/// Forget every "for this session" answer.
pub fn ask_again() {
    gate().allowed.clear();
}

/// Features that sent nothing because they send on their own and the user
/// wants to see requests first.
pub fn paused() -> Vec<(Feature, String)> {
    let mut paused: Vec<_> = gate().paused.iter().cloned().collect();
    paused.sort();
    paused
}

/// Model requests of this session, newest first.
pub fn model_requests() -> Vec<ModelRequest> {
    gate().requests.iter().rev().cloned().collect()
}

pub fn clear_model_requests() {
    gate().requests.clear();
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ask {
    No,
    Yes,
    /// Hold back without asking: it would interrupt on every keystroke.
    Pause,
}

fn must_ask(mode: AiPreview, automatic: bool, elsewhere: bool, allowed: bool) -> Ask {
    let wanted = match mode {
        AiPreview::Never => false,
        // An automatic feature was switched on in Settings for this host.
        AiPreview::FirstTime => elsewhere && !automatic,
        AiPreview::Elsewhere => elsewhere,
        AiPreview::All => true,
    };
    match (wanted && !allowed, automatic) {
        (false, _) => Ask::No,
        (true, true) => Ask::Pause,
        (true, false) => Ask::Yes,
    }
}

fn keep(requests: &mut VecDeque<ModelRequest>, request: ModelRequest) {
    requests.push_back(request);
    let mut bytes: usize = requests.iter().map(|r| r.body.len()).sum();
    while bytes > KEPT_BYTES && requests.len() > 1 {
        bytes -= requests.pop_front().map_or(0, |r| r.body.len());
    }
}

/// The address that tells where Ollama runs a model, for a request to Ollama.
fn ollama_show_url(url: &reqwest::Url) -> Option<reqwest::Url> {
    let path = url.path();
    let prefix = ["/api/chat", "/api/generate", "/api/embed"]
        .iter()
        .find_map(|end| path.strip_suffix(end))
        .or_else(|| {
            let start = path.find("/v1/")?;
            (url.port() == Some(OLLAMA_PORT)).then_some(&path[..start])
        })?;
    let mut show = url.clone();
    show.set_path(&format!("{prefix}/api/show"));
    show.set_query(None);
    Some(show)
}

/// Where the program a request goes to has the text for a model read.
#[derive(Debug, PartialEq, Eq)]
enum PassedOn {
    /// It keeps the text, as far as it says.
    No,
    To(String),
    /// Ollama was asked and gave no usable answer.
    Unknown,
}

impl PassedOn {
    fn of(host: Option<String>) -> Self {
        host.map_or(Self::No, Self::To)
    }
}

/// Whether Ollama on this computer passes the text for `model` on. Other local
/// programs do not say.
async fn passed_on_to(client: &reqwest::Client, url: &reqwest::Url, model: &str) -> PassedOn {
    if !is_this_computer(url.host_str().unwrap_or_default()) {
        return PassedOn::No;
    }
    if is_ollama_cloud_model(model) {
        return PassedOn::To(OLLAMA_CLOUD.to_string());
    }
    let Some(show) = ollama_show_url(url) else {
        return PassedOn::No;
    };
    let key = (show.to_string(), model.to_string());
    let known = gate().runs_on.get(&key).cloned();
    if let Some((at, host)) = known
        && at.elapsed() < ASK_OLLAMA_AFTER
    {
        return PassedOn::of(host);
    }
    let answer = client
        .post(show)
        .timeout(Duration::from_secs(5))
        .json(&serde_json::json!({ "model": model }))
        .send()
        .await;
    let answer = match answer {
        Ok(answer) if answer.status().is_success() => answer.json::<serde_json::Value>().await,
        // No such model, or a program that is not Ollama.
        Ok(answer) if answer.status() == reqwest::StatusCode::NOT_FOUND => {
            Ok(serde_json::Value::Null)
        }
        // Nothing runs there, so the request itself fails too.
        Err(error) if error.is_connect() => return PassedOn::No,
        Ok(_) | Err(_) => return PassedOn::Unknown,
    };
    let Ok(answer) = answer else {
        return PassedOn::Unknown;
    };
    let host = answer["remote_host"]
        .as_str()
        .filter(|remote| !remote.is_empty())
        .map(|remote| {
            reqwest::Url::parse(remote)
                .ok()
                .and_then(|url| url.host_str().map(str::to_string))
                .unwrap_or_else(|| remote.to_string())
        });
    gate().runs_on.insert(key, (Instant::now(), host.clone()));
    PassedOn::of(host)
}

/// Send a finished request to a model: refuse it offline, show it first when
/// the user wants that, and keep the body for the Privacy page. `request`
/// must come from a [`Client`] of the same `feature`.
pub async fn send_to_model(
    feature: Feature,
    model: &str,
    request: reqwest::RequestBuilder,
) -> Result<reqwest::Response, SendError> {
    let (client, request) = request.build_split();
    let request = request?;
    let host = request.url().host_str().unwrap_or_default().to_string();
    // Logged as stopped when the request was started.
    if host == BLOCKED_HOST {
        return Err(NotSent::Offline.into());
    }
    let passed_on = passed_on_to(&client, request.url(), model).await;
    let host = match &passed_on {
        PassedOn::To(remote) => remote.clone(),
        PassedOn::No | PassedOn::Unknown => host,
    };
    // What is not known counts as leaving.
    let elsewhere = passed_on == PassedOn::Unknown || !is_this_computer(&host);
    let body: Arc<str> = request
        .body()
        .and_then(|body| body.as_bytes())
        .map(String::from_utf8_lossy)
        .unwrap_or_default()
        .into();
    let verdict = match passed_on {
        PassedOn::To(_) if offline() => Err(NotSent::OfflineCloudModel),
        PassedOn::Unknown if offline() => Err(NotSent::Offline),
        _ => ask(feature, &host, model, elsewhere, &body).await,
    };
    record(feature, &host, verdict.is_ok());
    let written = write_send(ModelSend {
        feature,
        host: host.clone(),
        model: Some(model.to_string()),
        bytes: Some(body.len()),
        elsewhere,
        held_back: verdict.err(),
    });
    keep(
        &mut gate().requests,
        ModelRequest {
            at: SystemTime::now(),
            feature,
            host,
            model: model.to_string(),
            elsewhere,
            body,
            sent: verdict.is_ok(),
        },
    );
    let answer = match verdict {
        Ok(()) => client.execute(request).await.map_err(SendError::from),
        Err(why) => Err(why.into()),
    };
    // A command line may end right after the answer.
    if let Some(written) = written {
        let _ = written.await;
    }
    answer
}

/// For a client that sends text to a model without [`send_to_model`], so its
/// request cannot be shown first: refuse it offline, and hold it back while
/// the user wants to see such requests.
pub fn permit_unseen(feature: Feature, url: &str) -> Result<(), NotSent> {
    let host = reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default();
    permit_host(feature, host)
}

/// The same for a question handed to the SQLLY engine behind a relay or
/// bridge. That engine asks its own AI provider, which this app cannot see.
pub fn permit_remote_engine(feature: Feature) -> Result<(), NotSent> {
    permit_host(feature, REMOTE_ENGINE.to_string())
}

fn permit_host(feature: Feature, host: String) -> Result<(), NotSent> {
    if admit(feature, &host) == Verdict::Block {
        return Err(NotSent::Offline);
    }
    let mode = status().policy.ai_preview;
    let key = (feature, host);
    let elsewhere = !is_this_computer(&key.1);
    let mut gate = gate();
    let allowed = gate.allows(&key, mode, elsewhere);
    let verdict = match must_ask(mode, true, elsewhere, allowed) {
        Ask::No => Ok(()),
        Ask::Yes | Ask::Pause => Err(NotSent::Paused),
    };
    record(feature, &key.1, verdict.is_ok());
    let send = ModelSend {
        feature,
        host: key.1.clone(),
        model: None,
        bytes: None,
        elsewhere,
        held_back: verdict.err(),
    };
    if verdict.is_err() {
        gate.paused.insert(key);
    }
    drop(gate);
    write_send(send);
    verdict
}

async fn ask(
    feature: Feature,
    host: &str,
    model: &str,
    elsewhere: bool,
    body: &str,
) -> Result<(), NotSent> {
    let mode = status().policy.ai_preview;
    let key = (feature, host.to_string());
    let waiting = {
        let mut gate = gate();
        let allowed = gate.allows(&key, mode, elsewhere);
        match must_ask(mode, feature.is_automatic(), elsewhere, allowed) {
            Ask::No => return Ok(()),
            Ask::Pause => {
                gate.paused.insert(key);
                return Err(NotSent::Paused);
            }
            Ask::Yes => {}
        }
        let (reply, waiting) = oneshot::channel();
        let preview = Preview {
            feature,
            host: host.to_string(),
            model: model.to_string(),
            elsewhere,
            body: body.to_string(),
            reply,
        };
        let asked = gate
            .asker
            .as_ref()
            .is_some_and(|asker| asker.unbounded_send(preview).is_ok());
        if !asked {
            // A command line has no window. The default lets it run, since
            // the person typed the command; a stricter setting does not.
            return match mode {
                AiPreview::FirstTime => Ok(()),
                _ => Err(NotSent::NoOneToAsk),
            };
        }
        waiting
    };
    match waiting.await {
        // The yes counts for the setting the window was opened under.
        Ok(Answer::SendForSession) => gate().allow(key, mode, elsewhere),
        Ok(Answer::Send) if mode == AiPreview::FirstTime => gate().allow(key, mode, elsewhere),
        Ok(Answer::Send) => {}
        Ok(Answer::DontSend) | Err(_) => return Err(NotSent::Declined),
    }
    // The switch may have been turned on while the request waited.
    if elsewhere && offline() {
        return Err(NotSent::Offline);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_leaves_is_asked_about_and_automatic_features_pause() {
        use AiPreview::*;
        // (mode, automatic, elsewhere, allowed)
        assert_eq!(must_ask(FirstTime, false, true, false), Ask::Yes);
        assert_eq!(must_ask(FirstTime, false, true, true), Ask::No);
        assert_eq!(must_ask(FirstTime, false, false, false), Ask::No);
        assert_eq!(must_ask(FirstTime, true, true, false), Ask::No);
        assert_eq!(must_ask(Elsewhere, false, false, false), Ask::No);
        assert_eq!(must_ask(Elsewhere, true, true, false), Ask::Pause);
        assert_eq!(must_ask(Elsewhere, true, true, true), Ask::No);
        assert_eq!(must_ask(All, false, false, false), Ask::Yes);
        assert_eq!(must_ask(Never, false, true, false), Ask::No);
    }

    #[test]
    fn ollama_cloud_models_do_not_count_as_local() {
        assert!(is_ollama_cloud_model("gpt-oss:120b-cloud"));
        assert!(is_ollama_cloud_model("Some-Model:cloud "));
        assert!(!is_ollama_cloud_model("qwen2.5-coder:7b"));
        assert!(!is_ollama_cloud_model("cloudy:latest"));
    }

    /// `ollama cp gpt-oss:120b-cloud mine` gives a cloud model a plain name.
    /// The client's proxy does not exist, so this also fails if a request to
    /// this computer goes through a proxy.
    #[tokio::test]
    async fn a_renamed_cloud_model_counts_as_leaving_and_no_proxy_sees_it() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let body = if request[..read].starts_with(b"POST /api/show ") {
                    r#"{"remote_host":"https://ollama.com:443"}"#
                } else {
                    "{}"
                };
                let answer = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        let client = Client::new(Feature::AiChat, |builder| {
            builder.proxy(reqwest::Proxy::all("http://127.0.0.1:1").unwrap())
        })
        .unwrap();
        static WRITTEN: Mutex<Vec<ModelSend>> = Mutex::new(Vec::new());
        on_model_send(|send| WRITTEN.lock().unwrap().push(send));
        let request = client
            .post(format!("http://{address}/api/chat"))
            .body("{\"question\":1}");
        let _ = send_to_model(Feature::AiChat, "renamed-model-test", request).await;
        let logged = model_requests()
            .into_iter()
            .find(|request| request.model == "renamed-model-test")
            .expect("the request is kept");
        assert_eq!(
            (logged.host.as_str(), logged.elsewhere),
            (OLLAMA_CLOUD, true)
        );
        assert_eq!(&*logged.body, "{\"question\":1}");
        let written = WRITTEN.lock().unwrap().clone();
        let written = written
            .iter()
            .find(|send| send.model.as_deref() == Some("renamed-model-test"))
            .expect("the request is written before the answer is given");
        assert_eq!(
            (written.host.as_str(), written.elsewhere),
            (OLLAMA_CLOUD, true)
        );
        assert_eq!(written.bytes, Some(logged.body.len()));
        assert_eq!(written.held_back, None);
    }

    /// Ollama that gives no usable answer about a model. The paths it was
    /// asked for are kept.
    async fn busy_ollama() -> (std::net::SocketAddr, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let paths = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&request[..read]).into_owned();
                let path = text.split(' ').nth(1).unwrap_or_default().to_string();
                let status = if path == "/api/show" {
                    "500 Internal Server Error"
                } else {
                    "200 OK"
                };
                paths.lock().unwrap().push(path);
                let answer = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        (address, asked)
    }

    #[tokio::test]
    async fn a_model_ollama_does_not_describe_counts_as_leaving() {
        let (address, asked) = busy_ollama().await;
        let client = Client::new(Feature::AiReview, |builder| builder).unwrap();
        let request = || {
            client
                .post(format!("http://{address}/api/chat"))
                .body("{\"question\":1}")
        };
        let held = OfflineHere::start();
        let stopped = send_to_model(Feature::AiReview, "undescribed-model", request()).await;
        drop(held);
        assert!(matches!(stopped, Err(SendError::NotSent(NotSent::Offline))));
        assert_eq!(*asked.lock().unwrap(), ["/api/show"]);

        let _ = send_to_model(Feature::AiReview, "undescribed-model", request()).await;
        let logged = model_requests()
            .into_iter()
            .find(|request| request.model == "undescribed-model")
            .expect("the request is kept");
        assert!(logged.elsewhere);
    }

    #[test]
    fn a_refusal_is_found_inside_an_error() {
        for why in NotSent::ALL {
            let error = format!("llm provider error: {why}");
            assert_eq!(NotSent::named_in(&error), Some(why));
        }
        assert_eq!(NotSent::named_in("HTTP 500"), None);
    }

    #[test]
    fn only_ollama_is_asked_where_a_model_runs() {
        let show = |url: &str| {
            ollama_show_url(&reqwest::Url::parse(url).unwrap()).map(|url| url.to_string())
        };
        assert_eq!(
            show("http://127.0.0.1:9000/x/api/embed?a=1").as_deref(),
            Some("http://127.0.0.1:9000/x/api/show")
        );
        assert_eq!(
            show("http://localhost:11434/v1/chat/completions").as_deref(),
            Some("http://localhost:11434/api/show")
        );
        assert_eq!(show("http://localhost:8080/v1/chat/completions"), None);
    }

    #[test]
    fn kept_bodies_are_bounded_but_the_newest_stays() {
        let request = |bytes: usize| ModelRequest {
            at: SystemTime::UNIX_EPOCH,
            feature: Feature::AiChat,
            host: "model.test".into(),
            model: "m".into(),
            elsewhere: true,
            body: "x".repeat(bytes).into(),
            sent: true,
        };
        let mut requests = VecDeque::new();
        keep(&mut requests, request(KEPT_BYTES / 2));
        keep(&mut requests, request(KEPT_BYTES / 2));
        assert_eq!(requests.len(), 2);
        keep(&mut requests, request(1));
        assert_eq!(requests.len(), 2);
        keep(&mut requests, request(KEPT_BYTES * 2));
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn the_blocked_client_never_connects_and_says_why() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let error = blocked_client()
            .expect("a client")
            .get(BLOCKED_URL)
            .send()
            .await
            .expect_err("nothing may be sent");
        assert_eq!(error_text(&error), NotSent::Offline.to_string());
        let mut source = std::error::Error::source(&error);
        let mut texts = Vec::new();
        while let Some(cause) = source {
            texts.push(cause.to_string());
            source = cause.source();
        }
        assert!(
            texts.iter().any(|text| text.contains("offline mode is on")),
            "{texts:?}"
        );
    }

    #[tokio::test]
    async fn a_stopped_model_request_is_reported_as_offline() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let request = blocked_client().expect("a client").post(BLOCKED_URL);
        let error = send_to_model(Feature::AiChat, "m", request.body("secret"))
            .await
            .expect_err("nothing may be sent");
        assert!(matches!(error, SendError::NotSent(NotSent::Offline)));
    }

    /// A server on this computer. It answers the first path with `first` and
    /// every other one with 200, and keeps what it was sent.
    async fn stand_in(first: impl Fn(u16) -> String) -> (u16, Arc<Mutex<Vec<String>>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let first = first(port);
        let got = Arc::new(Mutex::new(Vec::new()));
        let kept = Arc::clone(&got);
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = [0u8; 4096];
                let read = socket.read(&mut request).await.unwrap_or(0);
                let text = String::from_utf8_lossy(&request[..read]).into_owned();
                let answer = if text.contains(" /v1/first ") {
                    first.clone()
                } else {
                    "200 OK".to_string()
                };
                kept.lock().unwrap().push(text);
                let answer =
                    format!("HTTP/1.1 {answer}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = socket.write_all(answer.as_bytes()).await;
            }
        });
        (port, got)
    }

    fn ai_client(feature: Feature) -> reqwest::Client {
        let _ = rustls::crypto::ring::default_provider().install_default();
        builder_for(feature).no_proxy().build().unwrap()
    }

    #[tokio::test]
    async fn no_ai_request_follows_a_redirect_to_another_address() {
        const SECRETS: [&str; 2] = ["a-made-up-key", "a made-up question"];
        for status in ["301 Moved", "302 Found", "307 Temporary", "308 Permanent"] {
            let (other, arrived) = stand_in(|_| "200 OK".into()).await;
            // Another port, and another name for the same computer.
            for host in ["127.0.0.1", "localhost"] {
                let (port, _) = stand_in(|_| {
                    format!(
                        "{status}\r\nLocation: http://{host}:{other}/v1/next?k={}",
                        SECRETS[0]
                    )
                })
                .await;
                for feature in [Feature::AiChat, Feature::AiEmbeddings, Feature::AiSetup] {
                    let error = ai_client(feature)
                        .post(format!("http://127.0.0.1:{port}/v1/first"))
                        .bearer_auth(SECRETS[0])
                        .body(SECRETS[1])
                        .send()
                        .await
                        .expect_err("not followed");
                    let redirected = Redirected::of(&error).expect("says why");
                    assert_eq!(redirected.to, format!("http://{host}:{other}"));
                    assert_eq!(redirected.from, format!("http://127.0.0.1:{port}"));
                    let text = error_text(&error);
                    assert!(
                        SECRETS.iter().all(|secret| !text.contains(secret)),
                        "{text}"
                    );
                    assert!(matches!(SendError::from(error), SendError::Redirected(_)));
                }
            }
            assert_eq!(*arrived.lock().unwrap(), [""; 0], "{status}");
        }
    }

    #[tokio::test]
    async fn a_redirect_within_one_address_is_followed() {
        let (port, got) = stand_in(|_| "307 Temporary\r\nLocation: /v1/next".into()).await;
        let answer = ai_client(Feature::AiChat)
            .post(format!("http://127.0.0.1:{port}/v1/first"))
            .body("a question")
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 200);
        let got = got.lock().unwrap().clone();
        assert!(got[1].starts_with("POST /v1/next ") && got[1].ends_with("a question"));

        let (port, got) = stand_in(|_| "307 Temporary\r\nLocation: /v1/first".into()).await;
        let answer = ai_client(Feature::AiChat)
            .get(format!("http://127.0.0.1:{port}/v1/first"))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.status(), 307, "a circle ends");
        assert_eq!(got.lock().unwrap().len(), MAX_REDIRECTS + 1);
    }

    #[test]
    fn a_yes_counts_until_a_stricter_setting_or_another_place() {
        use AiPreview::{All, Elsewhere, FirstTime, Never};
        let key = (Feature::AiChat, "model.test".to_string());
        // (mode of the yes, it was for elsewhere, mode now, elsewhere now)
        for (given, was_elsewhere, now, elsewhere, holds) in [
            (FirstTime, true, FirstTime, true, true),
            (FirstTime, true, Elsewhere, true, false),
            (FirstTime, true, All, true, false),
            (Elsewhere, true, All, true, false),
            (Never, true, FirstTime, true, false),
            (Elsewhere, true, FirstTime, true, true),
            (All, true, Elsewhere, true, true),
            (All, false, All, true, false),
            (All, true, All, false, true),
        ] {
            let mut gate = Gate::default();
            assert!(!gate.allows(&key, now, elsewhere));
            gate.allow(key.clone(), given, was_elsewhere);
            let case = (given, was_elsewhere, now, elsewhere);
            assert_eq!(gate.allows(&key, now, elsewhere), holds, "{case:?}");
            let other = (Feature::AiChat, "other.test".to_string());
            assert!(!gate.allows(&other, now, elsewhere), "another provider");
        }
    }
}
