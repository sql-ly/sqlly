//! A report server for tests and demos, not a report server.
//!
//! Speaks the parts of `ReportService2010` and REST v2.0 this crate uses, in
//! the shapes of Microsoft's published WSDL and OpenAPI files, over real
//! sockets, and checks NTLMv2 proofs like a domain controller. It cannot run
//! a report. Most of it was written from documentation. What replacing a
//! definition keeps, how dates in parameter defaults read, the error codes and
//! that a write counts when its answer is lost were seen on a real SSRS 2019;
//! subscriptions, schedules and everything about the REST API were not.

use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use roxmltree::Node;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use crate::model::{
    CredentialRetrieval, DataSourceDefinition, ItemKind, NameValue, ParameterSetting, Policy,
    SharedSchedule, Subscription, item_name, join_path, parent_path, path_key,
};
use crate::ntlm::{self, Account};
use crate::secret::Secret;
use crate::soap::NAMESPACE;
use crate::xml::{child, child_bool, child_text, children, element, escape, parse, text};
use crate::{rdl, xml};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MockAuth {
    Anonymous,
    Basic,
    #[default]
    Ntlm,
    /// NTLM messages, but only under the name Negotiate.
    Negotiate,
    /// Offers Negotiate and answers without an NTLM challenge.
    KerberosOnly,
}

#[derive(Debug, Clone, Default)]
pub struct Stored {
    pub kind: ItemKind,
    pub path: String,
    pub id: String,
    pub description: String,
    pub hidden: bool,
    pub content: Vec<u8>,
    pub mime_type: String,
    pub source: Option<DataSourceDefinition>,
    /// Kept to check that passwords arrive; no answer ever has it.
    pub password: Option<String>,
    /// Data source name to shared path, or definition and password.
    pub bindings: Vec<(String, Binding)>,
    pub references: Vec<(String, Option<String>)>,
    pub parameters: Vec<ParameterSetting>,
    pub link: Option<String>,
    pub policies: Option<Vec<Policy>>,
    pub version: u32,
}

#[derive(Debug, Clone)]
pub enum Binding {
    Shared(Option<String>),
    Embedded(DataSourceDefinition, Option<String>),
}

/// What replacing a report's definition does to the connections and logins set
/// on it before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OldLogins {
    /// Kept for every data source whose name is still there, whatever the new
    /// definition says about it. SSRS 2019 does this.
    #[default]
    Kept,
    /// Back to what the new definition says. Not seen on a real server.
    Dropped,
    /// The connection and the user name stay, the password does not, and no
    /// answer tells. Not seen, and nobody could see it.
    KeptWithoutPassword,
}

#[derive(Debug, Clone, Default)]
pub struct StoredSubscription {
    pub subscription: Subscription,
    /// False when a person turned it off.
    pub enabled: bool,
    /// The server gave up on it.
    pub broken: bool,
}

/// Everything the server knows, open for tests to set up and look at.
#[derive(Debug, Default)]
pub struct State {
    pub items: BTreeMap<String, Stored>,
    pub schedules: Vec<SharedSchedule>,
    pub subscriptions: Vec<StoredSubscription>,
    /// Operations as they came in, `Name path`.
    pub log: Vec<String>,
    /// `Name path` or `Name` to fault code.
    pub faults: HashMap<String, String>,
    /// Sign-in answers accepted so far.
    pub handshakes: usize,
    /// Drops the connection on this operation, `Name path` or `Name`, before
    /// doing it. Several are separated by `|`.
    pub drop_on: Option<String>,
    /// Does this operation, then drops the connection without an answer.
    pub drop_after: Option<String>,
    /// Does this SOAP operation and keeps its answer back until the client
    /// hangs up.
    pub hold_after: Option<String>,
    holding: bool,
    /// REST requests by how they start, such as `GET System`, that fail with
    /// a status this many more times.
    pub rest_failures: Vec<(String, usize, u16)>,
    /// Answers an update of a file with success and keeps the old file, as
    /// people report of some portals.
    pub patch_ignores_content: bool,
    /// The same for the description and visibility.
    pub patch_ignores_details: bool,
    /// Keeps something else than what an update sent.
    pub updates_alter_content: bool,
    /// Gives definitions back laid out differently, meaning the same.
    pub reformats_definitions: bool,
    pub old_logins: OldLogins,
    /// The server's Windows is a German one, which matters to a request that
    /// names no language.
    pub german: bool,
    /// Whether the request being answered is in German.
    in_german: bool,
    /// Ids of shared schedules somebody paused.
    pub paused_schedules: Vec<String>,
    next_id: u32,
}

impl State {
    fn hits(planned: &Option<String>, operation: &str, path: &str) -> bool {
        planned
            .as_deref()
            .unwrap_or_default()
            .split('|')
            .any(|p| p == operation || p == format!("{operation} {path}"))
    }

    fn new_id(&mut self) -> String {
        self.next_id += 1;
        format!("00000000-0000-0000-0000-{:012}", self.next_id)
    }

    /// Adds an item and any folders missing above it.
    pub fn put(&mut self, path: &str, kind: ItemKind, content: impl Into<Vec<u8>>) -> &mut Stored {
        let parent = parent_path(path).to_owned();
        if parent != "/" && !self.items.contains_key(&path_key(&parent)) {
            self.put(&parent, ItemKind::Folder, Vec::new());
        }
        let id = self.new_id();
        let mut item = Stored {
            kind,
            path: path.to_owned(),
            id,
            content: content.into(),
            ..Stored::default()
        };
        bind_from_definition(&mut item, &self.items);
        let key = path_key(path);
        self.items.insert(key.clone(), item);
        self.items.get_mut(&key).expect("just added")
    }

    pub fn get(&self, path: &str) -> Option<&Stored> {
        self.items.get(&path_key(path))
    }

    pub fn paths(&self) -> Vec<&str> {
        self.items.values().map(|i| i.path.as_str()).collect()
    }
}

/// On upload a server reads references and parameters out of the RDL.
fn bind_from_definition(item: &mut Stored, items: &BTreeMap<String, Stored>) {
    let resolve = |reference: &str, kind: ItemKind| {
        let path = if reference.starts_with('/') {
            reference.to_owned()
        } else {
            join_path(parent_path(&item.path), reference)
        };
        items
            .get(&path_key(&path))
            .filter(|i| i.kind == kind)
            .map(|i| i.path.clone())
    };
    match item.kind {
        ItemKind::Report => {
            let Ok(report) = rdl::parse_report(&item.content) else {
                return;
            };
            let bindings: Vec<(String, Binding)> = report
                .data_sources
                .iter()
                .map(|s| {
                    let binding = match &s.reference {
                        Some(r) => Binding::Shared(resolve(r, ItemKind::DataSource)),
                        None => Binding::Embedded(
                            DataSourceDefinition {
                                extension: s.provider.clone().unwrap_or_default(),
                                connect_string: s.connect_string.clone().unwrap_or_default(),
                                use_original_connect_string: true,
                                credentials: if s.integrated_security {
                                    CredentialRetrieval::Integrated
                                } else {
                                    CredentialRetrieval::Prompt
                                },
                                ..DataSourceDefinition::default()
                            },
                            None,
                        ),
                    };
                    (s.name.clone(), binding)
                })
                .collect();
            let references = report
                .datasets
                .iter()
                .filter_map(|d| {
                    let r = d.shared_reference.as_deref()?;
                    Some((d.name.clone(), resolve(r, ItemKind::DataSet)))
                })
                .collect();
            // Defaults and whether to ask survive a new definition. The prompt
            // does not.
            let parameters = report
                .parameters
                .iter()
                .map(|p| {
                    item.parameters
                        .iter()
                        .find(|old| old.name == p.name)
                        .map(|old| ParameterSetting {
                            prompt: p.prompt.clone(),
                            ..old.clone()
                        })
                        .unwrap_or_else(|| ParameterSetting {
                            name: p.name.clone(),
                            data_type: p.data_type.clone(),
                            prompt: p.prompt.clone(),
                            prompt_user: !p.hidden,
                            nullable: p.nullable,
                            multi_value: p.multi_value,
                            default_from_query: p.default_from_query,
                            defaults: (!p.defaults.is_empty())
                                .then(|| p.defaults.iter().cloned().map(Some).collect()),
                            ..ParameterSetting::default()
                        })
                })
                .collect();
            item.bindings = bindings;
            item.references = references;
            item.parameters = parameters;
        }
        ItemKind::DataSet => {
            if let Ok(dataset) = rdl::parse_shared_dataset(&item.content) {
                item.bindings = vec![(
                    "DataSetDataSource".into(),
                    Binding::Shared(
                        dataset
                            .data_source
                            .as_deref()
                            .and_then(|r| resolve(r, ItemKind::DataSource)),
                    ),
                )];
            }
        }
        _ => {}
    }
}

#[derive(Debug, Clone)]
pub struct MockOptions {
    pub auth: MockAuth,
    pub user: String,
    pub password: String,
    /// REST API and the items only it knows.
    pub power_bi: bool,
    /// Before 2016 there was no way to turn a subscription off.
    pub can_disable_subscriptions: bool,
    pub version: String,
    pub edition: String,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            auth: MockAuth::Ntlm,
            user: "CORP\\ada".into(),
            password: "correct horse".into(),
            power_bi: true,
            can_disable_subscriptions: true,
            version: "15.0.1120.112".into(),
            edition: "Developer".into(),
        }
    }
}

pub struct MockServer {
    pub address: SocketAddr,
    pub state: Arc<Mutex<State>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockServer {
    /// Listens on this machine only. Port 0 picks a free one.
    pub async fn start(port: u16, options: MockOptions) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let options = Arc::new(options);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (state, options) = (shared.clone(), options.clone());
                tokio::spawn(async move {
                    let _ = serve(stream, state, options).await;
                });
            }
        });
        Ok(Self {
            address,
            state,
            task,
        })
    }

    pub fn url(&self) -> String {
        format!("http://{}/ReportServer", self.address)
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct Incoming {
    method: String,
    target: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Reply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Reply {
    fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            headers: vec![("Content-Type".into(), content_type.into())],
            body: body.into(),
        }
    }

    fn json(status: u16, value: &Value) -> Self {
        Self::new(status, "application/json", value.to_string())
    }

    fn unauthorized(schemes: &[String]) -> Self {
        let mut reply = Self::new(401, "text/html", "<html>401</html>");
        for scheme in schemes {
            reply
                .headers
                .push(("WWW-Authenticate".into(), scheme.clone()));
        }
        reply
    }
}

async fn read_request(stream: &mut BufReader<TcpStream>) -> std::io::Result<Option<Incoming>> {
    let mut line = String::new();
    if stream.read_line(&mut line).await? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let target = parts.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        stream.read_line(&mut line).await?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length = headers
        .get("content-length")
        .and_then(|l| l.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await?;
    Ok(Some(Incoming {
        method,
        target,
        headers,
        body,
    }))
}

async fn serve(
    stream: TcpStream,
    state: Arc<Mutex<State>>,
    options: Arc<MockOptions>,
) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut signed_in = options.auth == MockAuth::Anonymous;
    let mut exchange: Option<(Vec<u8>, Vec<u8>)> = None;
    while let Some(request) = read_request(&mut stream).await? {
        // Windows answers this one itself, before the report server sees it.
        if matches!(request.method.as_str(), "POST" | "PUT" | "PATCH")
            && !request.headers.contains_key("content-length")
        {
            let refusal =
                b"HTTP/1.1 411 Length Required\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
            return stream.get_mut().write_all(refusal).await;
        }
        let reply = match authorize(&request, &options, &state, &mut signed_in, &mut exchange) {
            Some(reply) => reply,
            None => {
                let (reply, hold) = {
                    let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
                    let reply = answer(&request, &mut state, &options);
                    (reply, std::mem::take(&mut state.holding))
                };
                if hold {
                    // Nothing more comes on this connection but its end.
                    let _ = stream.read_u8().await;
                    return Ok(());
                }
                match reply {
                    Some(reply) => reply,
                    None => return Ok(()),
                }
            }
        };
        let mut head = format!(
            "HTTP/1.1 {} X\r\nContent-Length: {}\r\n",
            reply.status,
            reply.body.len()
        );
        for (name, value) in &reply.headers {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str("\r\n");
        let out = stream.get_mut();
        out.write_all(head.as_bytes()).await?;
        out.write_all(&reply.body).await?;
        out.flush().await?;
    }
    Ok(())
}

/// `None` lets the request through.
fn authorize(
    request: &Incoming,
    options: &MockOptions,
    state: &Mutex<State>,
    signed_in: &mut bool,
    exchange: &mut Option<(Vec<u8>, Vec<u8>)>,
) -> Option<Reply> {
    let header = request.headers.get("authorization").map(String::as_str);
    match options.auth {
        MockAuth::Anonymous => None,
        MockAuth::Basic => {
            let expected = BASE64.encode(format!("{}:{}", options.user, options.password));
            (header != Some(&format!("Basic {expected}")))
                .then(|| Reply::unauthorized(&["Basic realm=\"reports\"".into()]))
        }
        MockAuth::KerberosOnly => Some(Reply::unauthorized(&["Negotiate".into()])),
        MockAuth::Ntlm | MockAuth::Negotiate => {
            let scheme = if options.auth == MockAuth::Ntlm {
                "NTLM"
            } else {
                "Negotiate"
            };
            let offer = || Some(Reply::unauthorized(&[scheme.to_owned()]));
            // A connection that has signed in stays signed in.
            let Some(header) = header else {
                return if *signed_in { None } else { offer() };
            };
            let Some(message) = header
                .strip_prefix(scheme)
                .and_then(|t| BASE64.decode(t.trim()).ok())
            else {
                return offer();
            };
            match message.get(8) {
                Some(1) => {
                    *signed_in = false;
                    let challenge = ntlm::verify::challenge(rand::random(), true);
                    let token = format!("{scheme} {}", BASE64.encode(&challenge));
                    *exchange = Some((message, challenge));
                    Some(Reply::unauthorized(&[token]))
                }
                Some(3) => {
                    let (hello, challenge) = exchange.take()?;
                    let account = Account::parse(&options.user, Secret::new(&options.password));
                    if ntlm::verify::accepts(&account, &hello, &challenge, &message, None) {
                        *signed_in = true;
                        state.lock().unwrap_or_else(|e| e.into_inner()).handshakes += 1;
                        None
                    } else {
                        offer()
                    }
                }
                _ => offer(),
            }
        }
    }
}

fn answer(request: &Incoming, state: &mut State, options: &MockOptions) -> Option<Reply> {
    let path = request.target.split('?').next().unwrap_or_default();
    if path.eq_ignore_ascii_case("/ReportServer/ReportService2010.asmx") {
        return soap(request, state, options);
    }
    if options.power_bi
        && let Some(rest) = path.strip_prefix("/Reports/api/v2.0/")
    {
        return self::rest(request, rest, state);
    }
    Some(Reply::new(404, "text/html", "<html>404</html>"))
}

fn fault(code: &str, message: &str) -> String {
    format!(
        "<soap:Fault><faultcode>soap:Server</faultcode><faultstring>{0}</faultstring><detail><ErrorCode xmlns=\"http://www.microsoft.com/sql/reportingservices\">{code}</ErrorCode><Message xmlns=\"http://www.microsoft.com/sql/reportingservices\">{0}</Message></detail></soap:Fault>",
        escape(message)
    )
}

fn soap(request: &Incoming, state: &mut State, options: &MockOptions) -> Option<Reply> {
    let respond = |status: u16, body: String| {
        let (number, edition) = (&options.version, &options.edition);
        let product = if options.power_bi {
            "Microsoft Power BI Report Server"
        } else {
            "Microsoft SQL Server Reporting Services"
        };
        Reply::new(
            status,
            "text/xml; charset=utf-8",
            format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"><soap:Header><ServerInfoHeader xmlns=\"{NAMESPACE}\"><ReportServerVersionNumber>{number}</ReportServerVersionNumber><ReportServerEdition>{edition}</ReportServerEdition><ReportServerVersion>{product} Version {number}</ReportServerVersion></ServerInfoHeader></soap:Header><soap:Body>{body}</soap:Body></soap:Envelope>"
            ),
        )
    };
    let body = xml::decode(&request.body).ok()?;
    let document = parse(&body, usize::MAX).ok()?;
    let call = child(document.root_element(), "Body")?.first_element_child()?;
    let operation = call.tag_name().name().to_owned();
    // The action must name the operation, or ASP.NET refuses it.
    let action = request
        .headers
        .get("soapaction")
        .cloned()
        .unwrap_or_default();
    if action.trim_matches('"') != format!("{NAMESPACE}/{operation}") {
        return Some(respond(
            500,
            fault(
                "",
                "Server did not recognize the value of HTTP Header SOAPAction.",
            ),
        ));
    }
    let path = call_path(&call, &operation);
    state.log.push(format!("{operation} {path}"));
    if State::hits(&state.drop_on, &operation, &path) {
        return None;
    }
    let key = format!("{operation} {path}");
    let planned = state
        .faults
        .get(&key)
        .or_else(|| state.faults.get(&operation));
    if let Some(code) = planned {
        let code = code.clone();
        return Some(respond(
            500,
            fault(&code, &format!("The mock was told to fail with {code}.")),
        ));
    }
    state.in_german = state.german && !request.headers.contains_key("accept-language");
    let result = run(&operation, call, &path, state, options);
    if State::hits(&state.drop_after, &operation, &path) {
        return None;
    }
    state.holding = State::hits(&state.hold_after, &operation, &path);
    Some(match result {
        Ok(inner) => respond(
            200,
            format!("<{operation}Response xmlns=\"{NAMESPACE}\">{inner}</{operation}Response>"),
        ),
        Err((code, message)) => respond(500, fault(code, &message)),
    })
}

fn call_path(call: &Node<'_, '_>, operation: &str) -> String {
    let field = |name: &str| child_text(*call, name).unwrap_or_default();
    match operation {
        "CreateFolder" => join_path(&field("Parent"), &field("Folder")),
        "CreateCatalogItem" => join_path(&field("Parent"), &field("Name")),
        "CreateDataSource" => join_path(&field("Parent"), &field("DataSource")),
        "CreateLinkedItem" => join_path(&field("Parent"), &field("ItemPath")),
        "GetDataSourceContents" | "SetDataSourceContents" => field("DataSource"),
        "ListSubscriptions" => field("ItemPathOrSiteURL"),
        _ => field("ItemPath"),
    }
}

/// A server makes up the prompt nobody sent.
fn received_definition(node: Node<'_, '_>) -> DataSourceDefinition {
    let mut definition = rdl::definition_from_node(node);
    if child(node, "Prompt").is_none() {
        definition.prompt =
            Some("Enter a user name and password to access the data source:".into());
    }
    definition
}

type Fault = (&'static str, String);

fn missing(path: &str) -> Fault {
    (
        "rsItemNotFound",
        format!("The item '{path}' cannot be found."),
    )
}

fn run(
    operation: &str,
    call: Node<'_, '_>,
    path: &str,
    state: &mut State,
    options: &MockOptions,
) -> Result<String, Fault> {
    let field = |name: &str| child_text(call, name).unwrap_or_default();
    let key = path_key(path);
    let stored = |state: &State| state.items.get(&key).cloned().ok_or_else(|| missing(path));
    match operation {
        "GetItemType" => Ok(element(
            "Type",
            if path == "/" {
                "Folder"
            } else {
                state
                    .items
                    .get(&key)
                    .map_or("Unknown", |i| i.kind.wire_name())
            },
        )),
        "ListChildren" => {
            if path != "/" {
                stored(state)?;
            }
            let recursive = child_bool(call, "Recursive");
            let items: String = state
                .items
                .values()
                .filter(|i| {
                    if recursive {
                        crate::model::is_under(&i.path, path)
                    } else {
                        path_key(parent_path(&i.path)) == key
                    }
                })
                .filter(|i| !i.kind.is_rest_only())
                .map(catalog_xml)
                .collect();
            Ok(format!("<CatalogItems>{items}</CatalogItems>"))
        }
        "GetProperties" => {
            let item = stored(state)?;
            Ok(format!(
                "<Values><Property>{}{}</Property></Values>",
                element("Name", "MimeType"),
                element("Value", &item.mime_type)
            ))
        }
        "GetItemDefinition" => {
            let mut item = stored(state)?;
            if state.reformats_definitions && item.kind == ItemKind::Report {
                let text = String::from_utf8_lossy(&item.content).replace("><", ">\n    <");
                // An empty element stays empty.
                item.content = text.replace(">\n    </", "></").into_bytes();
            }
            Ok(element("Definition", &BASE64.encode(&item.content)))
        }
        "GetDataSourceContents" => {
            let item = stored(state)?;
            let definition = item
                .source
                .ok_or(("rsWrongItemType", "This is not a data source.".to_owned()))?;
            Ok(format!(
                "<Definition>{}</Definition>",
                source_xml(&definition)
            ))
        }
        "GetItemDataSources" => {
            let list: String = stored(state)?
                .bindings
                .iter()
                .map(|(name, binding)| {
                    let inner = match binding {
                        Binding::Shared(Some(p)) if state.items.contains_key(&path_key(p)) => {
                            format!(
                                "<DataSourceReference>{}</DataSourceReference>",
                                element("Reference", p)
                            )
                        }
                        Binding::Shared(_) => "<InvalidDataSourceReference/>".to_owned(),
                        Binding::Embedded(d, _) => {
                            format!(
                                "<DataSourceDefinition>{}</DataSourceDefinition>",
                                source_xml(d)
                            )
                        }
                    };
                    format!("<DataSource>{}{inner}</DataSource>", element("Name", name))
                })
                .collect();
            Ok(format!("<DataSources>{list}</DataSources>"))
        }
        "GetItemReferences" => {
            let list: String = stored(state)?
                .references
                .iter()
                .map(|(name, to)| {
                    let to = to.as_ref().filter(|p| state.items.contains_key(&path_key(p)));
                    format!(
                        "<ItemReferenceData>{}{}<ReferenceType>DataSet</ReferenceType></ItemReferenceData>",
                        element("Name", name),
                        to.map(|p| element("Reference", p)).unwrap_or_default()
                    )
                })
                .collect();
            Ok(format!("<ItemReferences>{list}</ItemReferences>"))
        }
        "GetItemParameters" => {
            let list: String = stored(state)?
                .parameters
                .iter()
                .map(|p| parameter_xml(&spoken(p, state.in_german)))
                .collect();
            Ok(format!("<Parameters>{list}</Parameters>"))
        }
        "GetItemLink" => Ok(element("Link", &stored(state)?.link.unwrap_or_default())),
        "GetPolicies" => {
            let item = stored(state)?;
            let list: String = item
                .policies
                .clone()
                .unwrap_or_else(|| {
                    vec![Policy {
                        account: "BUILTIN\\Administrators".into(),
                        roles: vec!["Content Manager".into()],
                    }]
                })
                .iter()
                .map(|p| {
                    let roles: String = p
                        .roles
                        .iter()
                        .map(|r| format!("<Role>{}</Role>", element("Name", r)))
                        .collect();
                    format!(
                        "<Policy>{}<Roles>{roles}</Roles></Policy>",
                        element("GroupUserName", &p.account)
                    )
                })
                .collect();
            Ok(format!(
                "<Policies>{list}</Policies><InheritParent>{}</InheritParent>",
                item.policies.is_none()
            ))
        }
        "ListSchedules" => {
            let list: String = state
                .schedules
                .iter()
                .map(|s| {
                    format!(
                        "<Schedule>{}{}<Definition>{}</Definition><ReferencesPresent>false</ReferencesPresent><ScheduleStateName>{}</ScheduleStateName></Schedule>",
                        element("ScheduleID", &s.id),
                        element("Name", &s.name),
                        s.definition_xml,
                        if state.paused_schedules.contains(&s.id) {
                            "Paused"
                        } else {
                            "Ready"
                        }
                    )
                })
                .collect();
            Ok(format!("<Schedules>{list}</Schedules>"))
        }
        "ListSubscriptions" => {
            stored(state)?;
            let list: String = state
                .subscriptions
                .iter()
                .filter(|s| path_key(&s.subscription.report) == key)
                .map(|s| {
                    let d = &s.subscription;
                    format!(
                        "<Subscription>{}{}{}<DeliverySettings>{}</DeliverySettings>{}{}<Active>{}</Active>{}<IsDataDriven>{}</IsDataDriven></Subscription>",
                        element("SubscriptionID", &d.id),
                        element("Owner", d.owner.as_deref().unwrap_or("CORP\\ada")),
                        element("Path", &d.report),
                        extension_xml(d),
                        element("Description", d.description.as_deref().unwrap_or("")),
                        element("Status", if s.enabled { "Ready" } else { "Disabled" }),
                        active_xml(s),
                        element("EventType", &d.event_type),
                        d.data_driven
                    )
                })
                .collect();
            Ok(format!("<SubscriptionItems>{list}</SubscriptionItems>"))
        }
        "GetSubscriptionProperties" => {
            let id = field("SubscriptionID");
            let found = state
                .subscriptions
                .iter()
                .find(|s| s.subscription.id == id)
                .ok_or(("rsSubscriptionNotFound", "No such subscription.".to_owned()))?;
            let d = &found.subscription;
            Ok(format!(
                "{}<ExtensionSettings>{}</ExtensionSettings>{}<Active>{}</Active>{}{}{}<Parameters>{}</Parameters>",
                element("Owner", d.owner.as_deref().unwrap_or("CORP\\ada")),
                extension_xml(d),
                element("Description", d.description.as_deref().unwrap_or("")),
                active_xml(found),
                element("Status", if found.enabled { "Ready" } else { "Disabled" }),
                element("EventType", &d.event_type),
                element("MatchData", &d.match_data),
                values_xml(&d.parameters)
            ))
        }
        "CreateFolder" => {
            create_check(state, path, false)?;
            let item = state.put(path, ItemKind::Folder, Vec::new());
            apply_properties(item, call);
            Ok(format!("<ItemInfo>{}</ItemInfo>", catalog_xml(item)))
        }
        "CreateCatalogItem" => {
            create_check(state, path, child_bool(call, "Overwrite"))?;
            let kind = ItemKind::from_soap(&field("ItemType"));
            if matches!(kind, ItemKind::Unknown | ItemKind::LinkedReport) || kind.is_rest_only() {
                return Err(("rsInvalidItemType", "The item type is not valid.".into()));
            }
            let content = BASE64
                .decode(field("Definition"))
                .map_err(|_| ("rsInvalidXml", "The definition is not base64.".to_owned()))?;
            let bad = |e: crate::SsrsError| ("rsInvalidReportDefinition", e.to_string());
            match kind {
                ItemKind::Report => drop(rdl::parse_report(&content).map_err(bad)?),
                ItemKind::DataSet => drop(rdl::parse_shared_dataset(&content).map_err(bad)?),
                _ => {}
            }
            let others = state.items.clone();
            if !state.items.contains_key(&key) {
                state.put(path, kind, Vec::new());
            }
            let old_logins = state.old_logins;
            let item = state.items.get_mut(&key).ok_or_else(|| missing(path))?;
            item.content = content;
            item.version += 1;
            let before = std::mem::take(&mut item.bindings);
            bind_from_definition(item, &others);
            for (name, binding) in &mut item.bindings {
                let old = before.iter().find(|(n, _)| n == name);
                let Some((_, old)) = old.filter(|_| old_logins != OldLogins::Dropped) else {
                    continue;
                };
                *binding = old.clone();
                if let Binding::Embedded(_, password) = binding
                    && old_logins == OldLogins::KeptWithoutPassword
                {
                    *password = None;
                }
            }
            apply_properties(item, call);
            Ok("<ItemInfo/>".into())
        }
        "CreateDataSource" => {
            create_check(state, path, child_bool(call, "Overwrite"))?;
            let node = child(call, "Definition")
                .ok_or(("rsMissingElement", "Definition is missing.".to_owned()))?;
            if !state.items.contains_key(&key) {
                state.put(path, ItemKind::DataSource, Vec::new());
            }
            let item = state.items.get_mut(&key).ok_or_else(|| missing(path))?;
            item.source = Some(received_definition(node));
            item.password = child_text(node, "Password");
            item.version += 1;
            apply_properties(item, call);
            Ok("<ItemInfo/>".into())
        }
        "CreateLinkedItem" => {
            create_check(state, path, false)?;
            let link = field("Link");
            let target = state
                .items
                .get(&path_key(&link))
                .cloned()
                .ok_or_else(|| missing(&link))?;
            let item = state.put(path, ItemKind::LinkedReport, Vec::new());
            item.link = Some(target.path);
            item.parameters = target.parameters;
            apply_properties(item, call);
            Ok(String::new())
        }
        "SetItemLink" => {
            let link = field("Link");
            if !state.items.contains_key(&path_key(&link)) {
                return Err(missing(&link));
            }
            let item = state.items.get_mut(&key).ok_or_else(|| missing(path))?;
            item.link = Some(link);
            Ok(String::new())
        }
        "SetProperties" => {
            let item = state.items.get_mut(&key).ok_or_else(|| missing(path))?;
            apply_properties(item, call);
            Ok(String::new())
        }
        "SetItemDataSources" => {
            let known = state.items.clone();
            let item = state.items.get_mut(&key).ok_or_else(|| missing(path))?;
            for source in child(call, "DataSources")
                .iter()
                .flat_map(|l| children(*l, "DataSource"))
            {
                let name = child_text(source, "Name").unwrap_or_default();
                let slot = item
                    .bindings
                    .iter_mut()
                    .find(|(n, _)| *n == name)
                    .ok_or_else(|| {
                        (
                            "rsDataSourceNotFound",
                            format!("The data source '{name}' cannot be found."),
                        )
                    })?;
                if let Some(reference) = child(source, "DataSourceReference") {
                    let to = child_text(reference, "Reference").unwrap_or_default();
                    if known
                        .get(&path_key(&to))
                        .is_none_or(|i| i.kind != ItemKind::DataSource)
                    {
                        return Err(missing(&to));
                    }
                    slot.1 = Binding::Shared(Some(to));
                } else if let Some(definition) = child(source, "DataSourceDefinition") {
                    slot.1 = Binding::Embedded(
                        received_definition(definition),
                        child_text(definition, "Password"),
                    );
                }
            }
            Ok(String::new())
        }
        "SetItemReferences" => {
            let known = state.items.clone();
            let item = state.items.get_mut(&key).ok_or_else(|| missing(path))?;
            for r in child(call, "ItemReferences")
                .iter()
                .flat_map(|l| children(*l, "ItemReference"))
            {
                let (name, to) = (
                    child_text(r, "Name").unwrap_or_default(),
                    child_text(r, "Reference").unwrap_or_default(),
                );
                if !known.contains_key(&path_key(&to)) {
                    return Err(missing(&to));
                }
                if let Some(slot) = item.references.iter_mut().find(|(n, _)| *n == name) {
                    slot.1 = Some(to);
                }
            }
            Ok(String::new())
        }
        "SetItemParameters" => {
            let in_german = state.in_german;
            let item = state.items.get_mut(&key).ok_or_else(|| missing(path))?;
            for p in child(call, "Parameters")
                .iter()
                .flat_map(|l| children(*l, "ItemParameter"))
            {
                let name = child_text(p, "Name").unwrap_or_default();
                let slot = item
                    .parameters
                    .iter_mut()
                    .find(|s| s.name == name)
                    .ok_or_else(|| {
                        (
                            "rsUnknownReportParameter",
                            format!("There is no parameter '{name}'."),
                        )
                    })?;
                if let Some(prompt) = child_text(p, "Prompt") {
                    slot.prompt = Some(prompt);
                }
                slot.prompt_user = child_bool(p, "PromptUser");
                if let Some(list) = child(p, "DefaultValues") {
                    slot.defaults = Some(
                        children(list, "Value")
                            .map(|v| {
                                let nil = v.attributes().any(|a| a.name() == "nil");
                                let value = || match slot.data_type.as_str() {
                                    "DateTime" => understood(&text(v), in_german),
                                    _ => text(v),
                                };
                                (!nil).then(value)
                            })
                            .collect(),
                    );
                }
            }
            Ok(String::new())
        }
        "SetPolicies" => {
            let policies: Vec<Policy> = child(call, "Policies")
                .iter()
                .flat_map(|l| children(*l, "Policy"))
                .map(|p| Policy {
                    account: child_text(p, "GroupUserName").unwrap_or_default(),
                    roles: child(p, "Roles")
                        .iter()
                        .flat_map(|r| children(*r, "Role"))
                        .filter_map(|r| child_text(r, "Name"))
                        .collect(),
                })
                .collect();
            if let Some(p) = policies
                .iter()
                .find(|p| p.account.starts_with("OLDSERVER\\"))
            {
                return Err((
                    "rsUnknownUserName",
                    format!("The user or group name '{}' is not recognized.", p.account),
                ));
            }
            state
                .items
                .get_mut(&key)
                .ok_or_else(|| missing(path))?
                .policies = Some(policies);
            Ok(String::new())
        }
        "InheritParentSecurity" => {
            state
                .items
                .get_mut(&key)
                .ok_or_else(|| missing(path))?
                .policies = None;
            Ok(String::new())
        }
        "CreateSchedule" => {
            let definition_xml = child(call, "ScheduleDefinition")
                .map(xml::inner_xml_plain)
                .unwrap_or_default();
            let name = field("Name");
            if state
                .schedules
                .iter()
                .any(|s| s.name.to_lowercase() == name.to_lowercase())
            {
                return Err((
                    "rsScheduleAlreadyExists",
                    format!("The schedule '{name}' already exists."),
                ));
            }
            let id = state.new_id();
            state.schedules.push(SharedSchedule {
                id: id.clone(),
                name,
                definition_xml,
                ..SharedSchedule::default()
            });
            Ok(element("ScheduleID", &id))
        }
        "CreateSubscription" => {
            stored(state)?;
            let match_data = field("MatchData");
            let is_schedule = match_data.trim_start().starts_with('<');
            if !is_schedule && !state.schedules.iter().any(|s| s.id == match_data) {
                return Err(("rsInvalidParameter", "The schedule is not valid.".into()));
            }
            let values = |list: Option<Node<'_, '_>>| -> Vec<NameValue> {
                list.iter()
                    .flat_map(|l| children(*l, "ParameterValue"))
                    .map(|v| NameValue {
                        name: child_text(v, "Name").unwrap_or_default(),
                        value: child_text(v, "Value"),
                    })
                    .collect()
            };
            let extension = child(call, "ExtensionSettings");
            let id = state.new_id();
            state.subscriptions.push(StoredSubscription {
                subscription: Subscription {
                    id: id.clone(),
                    report: path.to_owned(),
                    description: Some(field("Description")).filter(|d| !d.is_empty()),
                    delivery_extension: extension
                        .and_then(|e| child_text(e, "Extension"))
                        .unwrap_or_default(),
                    delivery_settings: values(extension.and_then(|e| child(e, "ParameterValues"))),
                    event_type: field("EventType"),
                    match_data,
                    parameters: values(child(call, "Parameters")),
                    ..Subscription::default()
                },
                enabled: true,
                broken: false,
            });
            Ok(element("SubscriptionID", &id))
        }
        "DisableSubscription" if options.can_disable_subscriptions => {
            let id = field("SubscriptionID");
            if !state.subscriptions.iter().any(|s| s.subscription.id == id) {
                return Err((
                    "rsSubscriptionNotFound",
                    format!("The subscription '{id}' cannot be found."),
                ));
            }
            for s in &mut state.subscriptions {
                if s.subscription.id == id {
                    s.enabled = false;
                }
            }
            Ok(String::new())
        }
        "EnableSubscription" if options.can_disable_subscriptions => {
            let id = field("SubscriptionID");
            for s in &mut state.subscriptions {
                if s.subscription.id == id {
                    s.enabled = true;
                }
            }
            Ok(String::new())
        }
        "DeleteSubscription" => {
            let id = field("SubscriptionID");
            state.subscriptions.retain(|s| s.subscription.id != id);
            Ok(String::new())
        }
        other => Err((
            "rsOperationNotSupported",
            format!("{other} is not supported."),
        )),
    }
}

/// `DisabledByUser` as in Microsoft's script that lists disabled ones; the
/// other flags say why the server itself gave up.
fn active_xml(stored: &StoredSubscription) -> String {
    let mut out = String::new();
    if !stored.enabled {
        out.push_str("<DisabledByUser>true</DisabledByUser>");
    }
    if stored.broken {
        out.push_str("<InvalidParameterValue>true</InvalidParameterValue>");
    }
    out
}

fn create_check(state: &State, path: &str, overwrite: bool) -> Result<(), Fault> {
    let parent = parent_path(path);
    if parent != "/" && !state.items.contains_key(&path_key(parent)) {
        return Err(missing(parent));
    }
    if item_name(path).contains([
        ':', '?', ';', '@', '&', '=', '+', '$', ',', '\\', '*', '<', '>', '|', '"',
    ]) {
        return Err((
            "rsInvalidItemName",
            format!("The name of the item '{path}' is not valid."),
        ));
    }
    if !overwrite && state.items.contains_key(&path_key(path)) {
        return Err((
            "rsItemAlreadyExists",
            format!("The item '{path}' already exists."),
        ));
    }
    Ok(())
}

fn apply_properties(item: &mut Stored, call: Node<'_, '_>) {
    for property in child(call, "Properties")
        .iter()
        .flat_map(|l| children(*l, "Property"))
    {
        let value = child_text(property, "Value").unwrap_or_default();
        match child_text(property, "Name").as_deref() {
            Some("Description") => item.description = value,
            Some("Hidden") => item.hidden = value.eq_ignore_ascii_case("true"),
            Some("MimeType") => item.mime_type = value,
            _ => {}
        }
    }
}

fn catalog_xml(item: &Stored) -> String {
    format!(
        "<CatalogItem>{}{}{}{}{}{}<Hidden>{}</Hidden><ModifiedDate>2026-11-02T08:15:00.0000000+00:00</ModifiedDate><ModifiedBy>CORP\\ada</ModifiedBy></CatalogItem>",
        element("ID", &item.id),
        element("Name", item_name(&item.path)),
        element("Path", &item.path),
        element("TypeName", item.kind.wire_name()),
        element("Size", &item.content.len().to_string()),
        element("Description", &item.description),
        item.hidden,
    )
}

fn source_xml(d: &DataSourceDefinition) -> String {
    format!(
        "{}{}<UseOriginalConnectString>{}</UseOriginalConnectString><OriginalConnectStringExpressionBased>false</OriginalConnectStringExpressionBased><CredentialRetrieval>{}</CredentialRetrieval><WindowsCredentials>{}</WindowsCredentials><ImpersonateUser>{}</ImpersonateUser>{}{}<Enabled>{}</Enabled>",
        element("Extension", &d.extension),
        element("ConnectString", &d.connect_string),
        d.use_original_connect_string,
        d.credentials.wire_name(),
        d.windows_credentials,
        d.impersonate_user,
        d.prompt
            .as_deref()
            .map(|p| element("Prompt", p))
            .unwrap_or_default(),
        d.user_name
            .as_deref()
            .map(|u| element("UserName", u))
            .unwrap_or_default(),
        d.enabled,
    )
}

const MOMENT: &str = "%Y-%m-%dT%H:%M:%S";

/// Dates are given out in the language of the request.
fn spoken(parameter: &ParameterSetting, in_german: bool) -> ParameterSetting {
    let mut out = parameter.clone();
    if out.data_type != "DateTime" {
        return out;
    }
    for value in out.defaults.iter_mut().flatten().flatten() {
        let text = understood(value, false);
        if let Ok(moment) = chrono::NaiveDateTime::parse_from_str(&text, MOMENT) {
            let form = if in_german {
                "%d.%m.%Y %H:%M:%S"
            } else {
                "%-m/%-d/%Y %-I:%M:%S %p"
            };
            *value = moment.format(form).to_string();
        }
    }
    out
}

/// And read in it.
fn understood(text: &str, in_german: bool) -> String {
    let slashes = if in_german { "%d/%m/%Y" } else { "%m/%d/%Y" };
    let forms = [
        MOMENT.to_owned(),
        format!("{slashes} %I:%M:%S %p"),
        "%d.%m.%Y %H:%M:%S".to_owned(),
    ];
    let moment = forms
        .iter()
        .find_map(|form| chrono::NaiveDateTime::parse_from_str(text, form).ok());
    let day = || {
        chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
            .ok()?
            .and_hms_opt(0, 0, 0)
    };
    match moment.or_else(day) {
        Some(moment) => moment.format(MOMENT).to_string(),
        None => text.to_owned(),
    }
}

fn parameter_xml(p: &ParameterSetting) -> String {
    let defaults = p.defaults.as_ref().map(|list| {
        let values: String = list
            .iter()
            .map(|v| match v {
                Some(v) => element("Value", v),
                None => "<Value xsi:nil=\"true\" />".into(),
            })
            .collect();
        format!("<DefaultValues>{values}</DefaultValues>")
    });
    format!(
        "<ItemParameter>{}{}<Nullable>{}</Nullable><AllowBlank>{}</AllowBlank><MultiValue>{}</MultiValue>{}<PromptUser>{}</PromptUser><DefaultValuesQueryBased>{}</DefaultValuesQueryBased>{}</ItemParameter>",
        element("Name", &p.name),
        element("ParameterTypeName", &p.data_type),
        p.nullable,
        p.allow_blank,
        p.multi_value,
        element("Prompt", p.prompt.as_deref().unwrap_or("")),
        p.prompt_user,
        p.default_from_query,
        defaults.unwrap_or_default(),
    )
}

fn values_xml(values: &[NameValue]) -> String {
    values
        .iter()
        .map(|v| {
            format!(
                "<ParameterValue>{}{}</ParameterValue>",
                element("Name", &v.name),
                v.value
                    .as_deref()
                    .map(|t| element("Value", t))
                    .unwrap_or_default()
            )
        })
        .collect()
}

fn extension_xml(d: &Subscription) -> String {
    format!(
        "{}<ParameterValues>{}</ParameterValues>",
        element("Extension", &d.delivery_extension),
        values_xml(&d.delivery_settings)
    )
}

const XSRF: &str = "mock%2Ftoken%3D";

/// `None` drops the connection.
fn rest(request: &Incoming, rest: &str, state: &mut State) -> Option<Reply> {
    let call = format!("{} {}", request.method, percent_decode(rest));
    if state.drop_on.as_ref().is_some_and(|p| call.starts_with(p)) {
        return None;
    }
    let planned = state
        .rest_failures
        .iter_mut()
        .find(|(start, left, _)| *left > 0 && call.starts_with(start.as_str()));
    if let Some((_, left, status)) = planned {
        *left -= 1;
        return Some(Reply::new(*status, "text/html", "<html>later</html>"));
    }
    let reply = answer_rest(request, rest, state);
    if state
        .drop_after
        .as_ref()
        .is_some_and(|p| call.starts_with(p))
    {
        return None;
    }
    Some(reply)
}

fn answer_rest(request: &Incoming, rest: &str, state: &mut State) -> Reply {
    let rest = percent_decode(rest);
    state.log.push(format!("{} {rest}", request.method));
    if request.method != "GET"
        && request.headers.get("x-xsrf-token").map(String::as_str) != Some("mock/token=")
    {
        return Reply::json(
            403,
            &json!({"error": {"code": "", "message": "The XSRF token is missing."}}),
        );
    }
    let not_found = || {
        Reply::json(
            404,
            &json!({"error": {"code": "rsItemNotFound", "message": "Not found."}}),
        )
    };
    let row = |i: &Stored| {
        json!({
            "Id": i.id, "Name": item_name(&i.path), "Path": i.path, "Type": i.kind.wire_name(),
            "Description": i.description, "Hidden": i.hidden, "Size": i.content.len(),
            "ModifiedBy": "CORP\\ada", "ModifiedDate": "2026-11-02T08:15:00Z"
        })
    };
    // `Set(Path='/x')` with an optional tail.
    let by_path = rest.split_once("(Path='").and_then(|(set, tail)| {
        let end = tail.rfind("')")?;
        Some((
            set.to_owned(),
            tail[..end].replace("''", "'"),
            tail[end + 2..].to_owned(),
        ))
    });
    match (request.method.as_str(), rest.as_str(), by_path) {
        ("GET", "Me", _) => {
            let mut reply = Reply::json(200, &json!({"Username": "CORP\\ada"}));
            reply
                .headers
                .push(("Set-Cookie".into(), format!("XSRF-TOKEN={XSRF}; path=/")));
            reply
        }
        ("GET", "System", _) => Reply::json(200, &json!({"ProductName": "Power BI Report Server"})),
        ("GET", "CatalogItems", _) => {
            let rows: Vec<Value> = state.items.values().map(row).collect();
            Reply::json(200, &json!({"value": rows}))
        }
        ("GET", _, Some((set, path, tail))) => match state.get(&path) {
            None => not_found(),
            Some(item) if tail == "/Content/$value" => {
                Reply::new(200, "application/octet-stream", item.content.clone())
            }
            Some(item) if set == "Kpis" => {
                let mut kpi: Value = serde_json::from_slice(&item.content).unwrap_or(json!({}));
                kpi["Id"] = json!(item.id);
                kpi["Path"] = json!(item.path);
                Reply::json(200, &kpi)
            }
            Some(item) => Reply::json(200, &row(item)),
        },
        ("POST", _, Some((set, path, tail))) if tail == "/Model.Upload" => {
            let kind = if set == "PowerBIReports" {
                ItemKind::PowerBiReport
            } else {
                ItemKind::ExcelWorkbook
            };
            let start = request
                .body
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .map_or(0, |i| i + 4);
            let end = request
                .body
                .windows(4)
                .rposition(|w| w == b"\r\n--")
                .unwrap_or(request.body.len());
            state.put(&path, kind, request.body[start..end].to_vec());
            Reply::json(201, &json!({}))
        }
        ("POST" | "PATCH" | "PUT", target, _) if target.starts_with("CatalogItems") => {
            let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
                return Reply::json(400, &json!({"error": {"code": "", "message": "Bad JSON."}}));
            };
            let path = body["Path"].as_str().unwrap_or_default().to_owned();
            let kind = ItemKind::from_rest(
                body["@odata.type"]
                    .as_str()
                    .unwrap_or_default()
                    .trim_start_matches("#Model."),
            );
            if request.method == "POST" && state.get(&path).is_some() {
                return Reply::json(
                    409,
                    &json!({"error": {"code": "rsItemAlreadyExists", "message": "Exists."}}),
                );
            }
            let content = match body["Content"].as_str() {
                Some(content) => BASE64.decode(content).ok(),
                None if kind == ItemKind::Kpi => Some(request.body.clone()),
                None => None,
            };
            if state.get(&path).is_none() {
                state.put(&path, kind, Vec::new());
            }
            if let Some(item) = state.items.get_mut(&path_key(&path)) {
                let patch = request.method == "PATCH";
                if let Some(content) = content.filter(|_| !(patch && state.patch_ignores_content)) {
                    item.content = content;
                    if request.method != "POST" && state.updates_alter_content {
                        item.content.extend_from_slice(b" altered");
                    }
                }
                if !(patch && state.patch_ignores_details) {
                    item.description = body["Description"].as_str().unwrap_or_default().to_owned();
                    item.hidden = body["Hidden"].as_bool().unwrap_or(false);
                }
            }
            Reply::json(if request.method == "POST" { 201 } else { 204 }, &json!({}))
        }
        _ => not_found(),
    }
}

fn percent_decode(text: &str) -> String {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hex = text
            .get(i + 1..i + 3)
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(b)) => {
                out.push(b);
                i += 3;
            }
            (b, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The demo catalog: a made-up company's sales and finance reports.
pub fn seed_demo(state: &mut State) {
    let stored = |server: &str, database: &str| DataSourceDefinition {
        connect_string: format!("Data Source={server};Initial Catalog={database}"),
        credentials: CredentialRetrieval::Store,
        user_name: Some("CONTOSO\\svc_reports".into()),
        windows_credentials: true,
        ..DataSourceDefinition::default()
    };
    state
        .put("/Data Sources/Sales", ItemKind::DataSource, Vec::new())
        .source = Some(stored("sql-prod-01", "Sales"));
    state
        .put("/Data Sources/Finance", ItemKind::DataSource, Vec::new())
        .source = Some(DataSourceDefinition {
        connect_string: "Data Source=sql-prod-02;Initial Catalog=Finance".into(),
        ..DataSourceDefinition::default()
    });
    state.put(
        "/Datasets/Regions",
        ItemKind::DataSet,
        "<SharedDataSet xmlns=\"http://schemas.microsoft.com/sqlserver/reporting/2010/01/shareddatasetdefinition\"><DataSet Name=\"\"><Query><DataSourceReference>/Data Sources/Sales</DataSourceReference><CommandText>SELECT RegionId, Name FROM dbo.Region ORDER BY Name</CommandText></Query></DataSet></SharedDataSet>",
    );
    let report = |source: &str, sql: &str, kind: &str, extra: &str| {
        let command = if kind.is_empty() {
            String::new()
        } else {
            format!("<CommandType>{kind}</CommandType>")
        };
        format!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n<Report xmlns=\"http://schemas.microsoft.com/sqlserver/reporting/2016/01/reportdefinition\">\n  <DataSources><DataSource Name=\"Main\"><DataSourceReference>{source}</DataSourceReference></DataSource></DataSources>\n  <DataSets><DataSet Name=\"Data\"><Query><DataSourceName>Main</DataSourceName>{command}<CommandText>{}</CommandText></Query></DataSet>{extra}</DataSets>\n  <ReportParameters><ReportParameter Name=\"FromDate\"><DataType>DateTime</DataType><Prompt>From</Prompt></ReportParameter></ReportParameters>\n</Report>\n",
            escape(sql)
        )
    };
    let regions = "<DataSet Name=\"Regions\"><SharedDataSet><SharedDataSetReference>/Datasets/Regions</SharedDataSetReference></SharedDataSet></DataSet>";
    let sales = "/Data Sources/Sales";
    let finance = "/Data Sources/Finance";
    for (path, source, sql, kind, extra, about) in [
        (
            "/Sales/Daily Orders",
            sales,
            "SELECT o.OrderId, o.OrderDate, o.Total, c.Name\nFROM dbo.Orders AS o JOIN dbo.Customer AS c ON c.CustomerId = o.CustomerId\nWHERE o.OrderDate >= @FromDate",
            "",
            regions,
            "Orders per day, with the customer",
        ),
        (
            "/Sales/Orders by Region",
            sales,
            "SELECT r.Name, SUM(o.Total) AS Total FROM dbo.Orders AS o JOIN dbo.Region AS r ON r.RegionId = o.RegionId GROUP BY r.Name",
            "",
            regions,
            "Totals per sales region",
        ),
        (
            "/Sales/Top Customers",
            sales,
            "dbo.GetTopCustomers",
            "StoredProcedure",
            "",
            "The fifty largest customers",
        ),
        (
            "/Sales/Order Search",
            sales,
            "=\"SELECT OrderId, Total FROM dbo.Orders WHERE \" & Parameters!Filter.Value",
            "",
            "",
            "Search with a free filter",
        ),
        (
            "/Finance/Open Invoices",
            finance,
            "SELECT InvoiceId, DueDate, Amount FROM dbo.Invoice WHERE PaidOn IS NULL",
            "",
            "",
            "Invoices nobody has paid yet",
        ),
        (
            "/Finance/Month End/Revenue",
            finance,
            "SELECT i.Month, SUM(i.Amount) AS Revenue FROM dbo.Invoice AS i GROUP BY i.Month",
            "",
            "",
            "Revenue for the month-end pack",
        ),
        (
            "/Finance/Month End/Cost Centers",
            finance,
            "EXEC dbo.GetCostCenters @FromDate",
            "",
            "",
            "Costs per center",
        ),
    ] {
        state
            .put(path, ItemKind::Report, report(source, sql, kind, extra))
            .description = about.into();
    }
    let link = state.put(
        "/Sales/West/Daily Orders West",
        ItemKind::LinkedReport,
        Vec::new(),
    );
    link.link = Some("/Sales/Daily Orders".into());
    link.parameters = vec![ParameterSetting {
        name: "FromDate".into(),
        data_type: "DateTime".into(),
        prompt: Some("From".into()),
        prompt_user: true,
        ..ParameterSetting::default()
    }];
    state
        .put(
            "/Images/logo.png",
            ItemKind::Resource,
            b"\x89PNG\r\n\x1a\ndemo".to_vec(),
        )
        .mime_type = "image/png".into();
    let id = state.new_id();
    state.schedules.push(SharedSchedule {
        id: id.clone(),
        name: "Every weekday 07:00".into(),
        definition_xml: "<StartDateTime>2024-01-01T07:00:00.000+00:00</StartDateTime><WeeklyRecurrence><WeeksInterval>1</WeeksInterval><DaysOfWeek><Monday>true</Monday><Tuesday>true</Tuesday><Wednesday>true</Wednesday><Thursday>true</Thursday><Friday>true</Friday></DaysOfWeek></WeeklyRecurrence>".into(),
        ..SharedSchedule::default()
    });
    let sub = state.new_id();
    state.subscriptions.push(StoredSubscription {
        enabled: true,
        broken: false,
        subscription: Subscription {
            id: sub,
            report: "/Sales/Daily Orders".into(),
            description: Some("Morning mail to sales".into()),
            delivery_extension: "Report Server Email".into(),
            delivery_settings: vec![
                NameValue {
                    name: "TO".into(),
                    value: Some("sales@contoso.example".into()),
                },
                NameValue {
                    name: "RenderFormat".into(),
                    value: Some("PDF".into()),
                },
            ],
            event_type: "TimedSubscription".into(),
            match_data: id,
            ..Subscription::default()
        },
    });
}

/// Connection settings for tests: signs in the way the mock expects.
pub fn connect(
    server: &MockServer,
    options: &MockOptions,
    label: &str,
) -> crate::server::RemoteServer {
    use crate::http::{Auth, TlsOptions};
    use crate::server::{Addresses, ConnectOptions, RemoteServer};
    let password = Secret::new(&options.password);
    RemoteServer::new(ConnectOptions {
        label: label.to_owned(),
        addresses: Addresses::parse(&server.url(), None).expect("a valid address"),
        auth: match options.auth {
            MockAuth::Anonymous => Auth::Anonymous,
            MockAuth::Basic => Auth::Basic {
                user: options.user.clone(),
                password,
            },
            _ => Auth::Windows(Account::parse(&options.user, password)),
        },
        tls: TlsOptions::default(),
        allow_plain_auth: true,
    })
    .expect("a valid configuration")
}
