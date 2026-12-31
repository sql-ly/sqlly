//! Addresses of semantic models: Power BI / Fabric workspaces and SQL Server
//! Analysis Services published over HTTP.
//!
//! The address decides which protocol is spoken and where a credential goes,
//! so every consumer (the driver, token minting, the connection editor, the
//! connection-URL parser) reads it through [`SemanticModelEndpoint::parse`]:
//!
//! * a Power BI workspace (`powerbi://api.powerbi.com/v1.0/myorg/<Workspace>`)
//!   or a browser link to a semantic model is queried over the Power BI REST
//!   API, and a Microsoft Entra token is only ever sent to
//!   [`POWER_BI_API_HOST`];
//! * an `http(s)` address with a path is an Analysis Services HTTP endpoint
//!   (`…/olap/msmdpump.dll`), which gets the profile's own user name and
//!   password and never a token.
//!
//! Everything else is refused with a reason, because the protocols behind it
//! (`asazure://`, a bare `server\instance`) are not implemented.

use std::fmt;

use crate::connection_url::ParseUrlError;

/// The only host an Entra token for Power BI is sent to.
pub const POWER_BI_API_HOST: &str = "api.powerbi.com";

/// The audience of the Power BI REST API plus the refresh/id-token scopes.
const POWER_BI_SCOPE: &str =
    "https://analysis.windows.net/powerbi/api/.default offline_access openid profile";

/// Browser hosts whose links name a workspace and a semantic model.
const POWER_BI_WEB_HOSTS: &[&str] = &[
    "app.powerbi.com",
    "app.fabric.microsoft.com",
    "msit.powerbi.com",
];

/// Connection-string keys naming the server, without their spaces.
const DATA_SOURCE_KEYS: &[&str] = &["datasource", "server"];
/// Connection-string keys naming the model.
const CATALOG_KEYS: &[&str] = &["initialcatalog", "catalog", "database"];

/// Whose view of the model a connection reads. Both narrow what comes back;
/// the service decides whether the signed-in account may use them.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SemanticModelSettings {
    /// Security roles to test, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    /// The user to impersonate (`EffectiveUserName`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_user_name: Option<String>,
}

impl SemanticModelSettings {
    /// Whether two connections see a model the same way.
    pub fn same(a: Option<&SemanticModelSettings>, b: Option<&SemanticModelSettings>) -> bool {
        let none = SemanticModelSettings::default();
        a.unwrap_or(&none) == b.unwrap_or(&none)
    }

    /// From form text: comma-separated roles and a user name. `None` when
    /// neither names anything.
    pub fn from_text(roles: &str, user: &str) -> Option<SemanticModelSettings> {
        let settings = SemanticModelSettings {
            roles: roles
                .split(',')
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(str::to_string)
                .collect(),
            effective_user_name: Some(user.trim().to_string()).filter(|u| !u.is_empty()),
        };
        (settings != SemanticModelSettings::default()).then_some(settings)
    }
}

/// Why an address was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticModelEndpointError {
    Empty,
    Malformed(String),
    /// `asazure://…`: Azure Analysis Services.
    AzureAnalysisServices,
    /// `server`, `server\instance` or `server:port`: the native TCP protocol.
    NativeServer(String),
    /// A workspace address naming a tenant other than `myorg`.
    OtherTenant(String),
    /// `powerbi://` on a host other than the public cloud's.
    UnsupportedCloud(String),
    /// A Power BI browser link that does not name a semantic model.
    NotAModelLink,
    /// A web address with no path, so not an Analysis Services endpoint.
    MissingPath(String),
    /// A whole connection string. Read as an address it would leave a
    /// password in plain sight and drop the roles it names.
    ConnectionString,
}

impl fmt::Display for SemanticModelEndpointError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use SemanticModelEndpointError::*;
        match self {
            Empty => write!(f, "the address is empty"),
            Malformed(detail) => write!(f, "the address is not valid: {detail}"),
            AzureAnalysisServices => write!(
                f,
                "Azure Analysis Services (asazure://) is not supported; its sign-in exchange is not published. Power BI and Fabric workspaces, and Analysis Services over HTTP, are"
            ),
            NativeServer(name) => write!(
                f,
                "'{name}' looks like a plain Analysis Services server name. Only servers published over HTTP are supported: enter the address of msmdpump.dll, such as https://server/olap/msmdpump.dll"
            ),
            OtherTenant(tenant) => write!(
                f,
                "the workspace address names the tenant '{tenant}'; only your own organization (myorg) is supported"
            ),
            UnsupportedCloud(host) => write!(
                f,
                "'{host}' is not the public Power BI service ({POWER_BI_API_HOST}); national clouds are not supported, and SQLLY will not send your sign-in there"
            ),
            NotAModelLink => write!(
                f,
                "that Power BI link does not name a semantic model; open the semantic model in the browser and copy its address, or use the workspace connection address"
            ),
            ConnectionString => write!(
                f,
                "that is a whole connection string; enter only its Data Source here, and the other parts in their own fields"
            ),
            MissingPath(host) => write!(
                f,
                "the address of '{host}' has no path; enter the full address of msmdpump.dll, such as https://{host}/olap/msmdpump.dll"
            ),
        }
    }
}

impl std::error::Error for SemanticModelEndpointError {}

/// Which workspace a Power BI connection reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PowerBiWorkspace {
    /// "My workspace", which the REST API addresses without a group.
    Mine,
    /// A workspace id (GUID).
    Id(String),
    /// A workspace name, looked up on connect.
    Name(String),
}

/// A validated address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticModelEndpoint {
    PowerBi {
        workspace: PowerBiWorkspace,
        /// The semantic model's id, when the address was a link to one.
        model_id: Option<String>,
        /// The model named by `Initial Catalog` in a pasted connection string.
        catalog: Option<String>,
    },
    Xmla {
        /// The full endpoint address.
        url: String,
        host: String,
        /// Plain `http`: a password would cross the network readable.
        plaintext: bool,
        catalog: Option<String>,
    },
}

impl SemanticModelEndpoint {
    /// Read an address on its own.
    pub fn parse(input: &str) -> Result<SemanticModelEndpoint, SemanticModelEndpointError> {
        if is_connection_string(input) {
            return Err(SemanticModelEndpointError::ConnectionString);
        }
        SemanticModelEndpoint::parse_address(input, None)
    }

    fn parse_address(
        address: &str,
        catalog: Option<String>,
    ) -> Result<SemanticModelEndpoint, SemanticModelEndpointError> {
        use SemanticModelEndpointError as E;
        let address = address.trim();
        // The rest of a connection string behind an address would be kept
        // and shown as part of it, password included, and its roles lost.
        if address.contains(';') {
            return Err(E::ConnectionString);
        }
        // Nor is anything that may be a setting repeated in an error.
        parse_plain_address(address, catalog).map_err(|error| match &error {
            E::NativeServer(said)
            | E::OtherTenant(said)
            | E::UnsupportedCloud(said)
            | E::MissingPath(said)
                if said.contains([';', '=']) =>
            {
                E::ConnectionString
            }
            _ => error,
        })
    }

    pub fn is_power_bi(&self) -> bool {
        matches!(self, SemanticModelEndpoint::PowerBi { .. })
    }

    /// Whether what is sent here can be read on the way: plain `http` to
    /// another computer.
    pub fn is_readable_on_the_network(&self) -> bool {
        matches!(
            self,
            SemanticModelEndpoint::Xmla { plaintext: true, host, .. } if !is_loopback(host)
        )
    }

    /// The model the address itself names, by name.
    pub fn catalog(&self) -> Option<&str> {
        match self {
            SemanticModelEndpoint::PowerBi { catalog, .. }
            | SemanticModelEndpoint::Xmla { catalog, .. } => catalog.as_deref(),
        }
    }
}

fn is_loopback(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    host == "localhost"
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn parse_plain_address(
    address: &str,
    catalog: Option<String>,
) -> Result<SemanticModelEndpoint, SemanticModelEndpointError> {
    use SemanticModelEndpointError as E;
    if address.is_empty() {
        return Err(E::Empty);
    }
    let lower = address.to_ascii_lowercase();
    if lower.starts_with("asazure://") || lower.contains(".asazure.windows.net") {
        return Err(E::AzureAnalysisServices);
    }
    if !address.contains("://") {
        return Err(E::NativeServer(address.to_string()));
    }
    let url = url::Url::parse(address).map_err(|e| E::Malformed(e.to_string()))?;
    let host = url
        .host_str()
        .map(str::to_ascii_lowercase)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| E::Malformed("no host".to_string()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(E::Malformed(
            "enter the user name and password in their own fields, not in the address".to_string(),
        ));
    }
    match url.scheme() {
        "powerbi" => parse_workspace(&url, &host, catalog),
        "http" | "https" if POWER_BI_WEB_HOSTS.contains(&host.as_str()) => {
            parse_browser_link(&url, catalog)
        }
        "http" | "https" => {
            if url.path().trim_matches('/').is_empty() {
                return Err(E::MissingPath(host));
            }
            if url.query().is_some() || url.fragment().is_some() {
                return Err(E::Malformed(
                    "an Analysis Services address has nothing after msmdpump.dll".to_string(),
                ));
            }
            Ok(SemanticModelEndpoint::Xmla {
                plaintext: url.scheme() == "http",
                url: url.to_string(),
                host,
                catalog,
            })
        }
        other => Err(E::Malformed(format!("unknown scheme '{other}'"))),
    }
}

/// The Entra scope a profile with this address signs in with. `None` when it
/// takes no token: nothing may be minted for an XMLA endpoint, nor for an
/// address that does not parse.
pub fn semantic_model_token_scope(server: &str) -> Option<String> {
    SemanticModelEndpoint::parse(server)
        .ok()?
        .is_power_bi()
        .then(|| POWER_BI_SCOPE.to_string())
}

/// Whether a pasted address can only mean a semantic model, so the
/// connection-URL parser may claim it. A generic `https://` address stays
/// with the engines that already read one.
pub fn is_semantic_model_address(input: &str) -> bool {
    match SemanticModelEndpoint::parse_address(&address_part(input), None) {
        Ok(SemanticModelEndpoint::PowerBi { .. }) => true,
        Ok(SemanticModelEndpoint::Xmla { url, .. }) => {
            url.to_ascii_lowercase().ends_with("/msmdpump.dll")
        }
        Err(_) => false,
    }
}

/// The address in `input` without the connection string around it.
pub fn address_part(input: &str) -> String {
    PastedModel::read(input).address
}

/// `input` without what may stand before its first pair: a stray `;`, or the
/// `OLEDB;` Excel shows its connection strings with.
fn first_pair(input: &str) -> &str {
    let mut rest = input.trim_start_matches([';', ' ']);
    if let Some(prefix) = rest.get(..6)
        && prefix.eq_ignore_ascii_case("oledb;")
    {
        rest = rest[6..].trim_start_matches([';', ' ']);
    }
    rest
}

fn is_connection_string(input: &str) -> bool {
    first_pair(input).split_once('=').is_some_and(|(key, _)| {
        !key.contains("://")
            && key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '_'))
    })
}

/// The parts of a pasted `Data Source=…;Initial Catalog=…;Roles=…`.
#[derive(Default)]
pub(crate) struct PastedModel {
    pub address: String,
    pub catalog: Option<String>,
    pub settings: Option<SemanticModelSettings>,
    pub username: Option<String>,
    pub password: Option<String>,
    /// Keys nothing here understands, so the form can say they were left
    /// out. None of them changes whose rows come back.
    pub ignored: Vec<String>,
    /// The first setting that does change that and cannot be kept.
    pub refused: Option<ParseUrlError>,
    /// The string is for a model whatever its address says: it names a model
    /// provider, or whose view of a model to show.
    pub names_a_model: bool,
}

/// What a setting outside the known ones means for whose rows come back.
/// `key` has only letters and digits.
fn refusal(key: &str, typed: &str, value: &str, power_bi: bool) -> Option<ParseUrlError> {
    let sign_in = |name: &str| Some(ParseUrlError::ModelSignInOption(name.to_string()));
    let misspelled = |suggestion| {
        Some(ParseUrlError::ModelOptionMisspelled {
            option: match key {
                "role" => "Role".to_string(),
                _ => typed.to_string(),
            },
            suggestion,
        })
    };
    let value = value.to_ascii_lowercase();
    match key {
        "customdata" => Some(ParseUrlError::ModelViewOption("CustomData".to_string())),
        // 1 leaves what a role hides out of the totals; the others are what
        // the server does anyway.
        "visualmode" | "defaultmdxvisualmode" if !matches!(value.as_str(), "0" | "2") => {
            Some(ParseUrlError::ModelViewOption("VisualMode".to_string()))
        }
        // Basic is what an Analysis Services address gets here, and a token
        // what Power BI gets.
        "integratedsecurity" if value != if power_bi { "claimstoken" } else { "basic" } => {
            sign_in("Integrated Security")
        }
        "sspi" => sign_in("SSPI"),
        "impersonationlevel" => sign_in("Impersonation Level"),
        "identitymode" if value != "default" => sign_in("Identity Mode"),
        "identityprovider" if !power_bi => sign_in("Identity Provider"),
        "accesstoken" => sign_in("AccessToken"),
        "authentication" | "authenticationscheme" | "extauthinfo" => sign_in(typed),
        key if key.contains("role") => misspelled("Roles"),
        key if key.contains("effective") || key.contains("impersonat") => {
            misspelled("EffectiveUserName")
        }
        _ => None,
    }
}

impl PastedModel {
    /// Anything that is not a list of pairs is the address.
    pub(crate) fn read(input: &str) -> PastedModel {
        let input = input.trim();
        if !is_connection_string(input) {
            return PastedModel {
                address: input.to_string(),
                ..Default::default()
            };
        }
        let input = first_pair(input);
        let mut out = PastedModel::default();
        let (mut roles, mut user) = (None, String::new());
        let mut others = Vec::new();
        for (typed, value) in crate::connection_url::connection_string_pairs(input) {
            let value = value.trim().to_string();
            let key: String = typed.chars().filter(|c| c.is_alphanumeric()).collect();
            if key == "roles" {
                roles = Some(value);
                continue;
            }
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                // The two spellings client libraries read. A server refuses
                // others, or ignores them and shows every row.
                "effectiveusername"
                    if matches!(typed.as_str(), "effectiveusername" | "effective user name") =>
                {
                    user = value
                }
                key if DATA_SOURCE_KEYS.contains(&key) => out.address = value,
                key if CATALOG_KEYS.contains(&key) => out.catalog = Some(value),
                "userid" | "uid" | "username" => out.username = Some(value),
                "password" | "pwd" => out.password = Some(value),
                // Says which Microsoft client library to load.
                "provider" => out.names_a_model |= value.to_ascii_lowercase().starts_with("msolap"),
                _ => others.push((key, typed, value)),
            }
        }
        out.names_a_model |= roles.is_some()
            || !user.is_empty()
            || others.iter().any(|(key, ..)| {
                key == "customdata" || (key.contains("role") && out.address.contains("://"))
            });
        let power_bi = out.endpoint().is_ok_and(|endpoint| endpoint.is_power_bi());
        out.settings =
            SemanticModelSettings::from_text(roles.as_deref().unwrap_or_default(), &user);
        out.refused = others
            .iter()
            .find_map(|(key, typed, value)| refusal(key, typed, value, power_bi));
        // To the server an empty list is "no role at all", not "all of mine".
        if roles.is_some() && out.settings.as_ref().is_none_or(|s| s.roles.is_empty()) {
            out.refused = Some(ParseUrlError::ModelViewOption("Roles".to_string()));
        }
        if power_bi {
            // Power BI takes the Microsoft account chosen in SQLLY.
            let given = [("Password", &out.password), ("User ID", &out.username)];
            for (name, _) in given.iter().filter(|(_, value)| value.is_some()) {
                out.refused = Some(ParseUrlError::ModelSignInOption(name.to_string()));
            }
        }
        // A quote that is never closed takes the settings after it along.
        // Extended Properties is itself a list of settings, even of one.
        if others.iter().any(|(key, _, value)| {
            value.contains('=') && (value.contains(';') || key == "extendedproperties")
        }) {
            out.refused = Some(ParseUrlError::Url(
                "a quoted value holds other settings; check the quotes, or remove that setting"
                    .to_string(),
            ));
        }
        out.ignored = others.into_iter().map(|(_, typed, _)| typed).collect();
        out
    }

    pub(crate) fn endpoint(&self) -> Result<SemanticModelEndpoint, SemanticModelEndpointError> {
        SemanticModelEndpoint::parse_address(&self.address, self.catalog.clone())
    }
}

/// `powerbi://api.powerbi.com/v1.0/myorg/<Workspace>`.
fn parse_workspace(
    url: &url::Url,
    host: &str,
    catalog: Option<String>,
) -> Result<SemanticModelEndpoint, SemanticModelEndpointError> {
    use SemanticModelEndpointError as E;
    if host != POWER_BI_API_HOST {
        return Err(E::UnsupportedCloud(host.to_string()));
    }
    let mut segments = url.path().split('/').filter(|s| !s.is_empty()).map(decode);
    let version = segments.next();
    let tenant = segments.next();
    let workspace = segments.next();
    if !version.is_some_and(|v| v.eq_ignore_ascii_case("v1.0")) {
        return Err(E::Malformed(
            "expected powerbi://api.powerbi.com/v1.0/myorg/<workspace>".to_string(),
        ));
    }
    if let Some(tenant) = tenant.filter(|t| !t.eq_ignore_ascii_case("myorg")) {
        return Err(E::OtherTenant(tenant));
    }
    let Some(workspace) = workspace.filter(|w| !w.trim().is_empty()) else {
        return Err(E::Malformed("the workspace name is missing".to_string()));
    };
    if segments.next().is_some() {
        return Err(E::Malformed(
            "the workspace name contains '/'; write it as %2F".to_string(),
        ));
    }
    Ok(SemanticModelEndpoint::PowerBi {
        workspace: PowerBiWorkspace::Name(workspace),
        model_id: None,
        catalog,
    })
}

/// `https://app.powerbi.com/groups/<guid|me>/datasets/<guid>/…` and Fabric's
/// `…/groups/<guid>/semanticmodels/<guid>`.
fn parse_browser_link(
    url: &url::Url,
    catalog: Option<String>,
) -> Result<SemanticModelEndpoint, SemanticModelEndpointError> {
    let segments: Vec<String> = url
        .path()
        .split('/')
        .filter(|s| !s.is_empty())
        .map(decode)
        .collect();
    let after = |names: &[&str]| {
        segments
            .iter()
            .position(|s| names.iter().any(|n| s.eq_ignore_ascii_case(n)))
            .and_then(|at| segments.get(at + 1))
    };
    let group = after(&["groups"]);
    let model = after(&["datasets", "semanticmodels"]).filter(|id| is_guid(id));
    let workspace = match group {
        Some(id) if id.eq_ignore_ascii_case("me") => PowerBiWorkspace::Mine,
        Some(id) if is_guid(id) => PowerBiWorkspace::Id(id.to_ascii_lowercase()),
        _ => return Err(SemanticModelEndpointError::NotAModelLink),
    };
    let Some(model) = model else {
        return Err(SemanticModelEndpointError::NotAModelLink);
    };
    Ok(SemanticModelEndpoint::PowerBi {
        workspace,
        model_id: Some(model.to_ascii_lowercase()),
        catalog,
    })
}

fn decode(segment: &str) -> String {
    percent_encoding::percent_decode_str(segment)
        .decode_utf8_lossy()
        .into_owned()
}

/// `8-4-4-4-12` hexadecimal digits. Ids go into request paths, so nothing
/// else is let through as one.
pub fn is_guid(text: &str) -> bool {
    let mut groups = text.split('-');
    [8, 4, 4, 4, 12].iter().all(|len| {
        groups
            .next()
            .is_some_and(|g| g.len() == *len && g.bytes().all(|b| b.is_ascii_hexdigit()))
    }) && groups.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use SemanticModelEndpointError as E;

    const GROUP: &str = "f089354e-8366-4e18-aea3-4cb4a3a50b48";
    const MODEL: &str = "cfafbeb1-8037-4d0c-896e-a46fb27ff229";

    #[test]
    fn workspace_addresses_are_read_as_microsoft_writes_them() {
        let parse = |s: &str| SemanticModelEndpoint::parse(s).unwrap();
        let paste = |s: &str| PastedModel::read(s).endpoint().unwrap();
        assert_eq!(
            parse("powerbi://api.powerbi.com/v1.0/myorg/Sales%20Workspace"),
            SemanticModelEndpoint::PowerBi {
                workspace: PowerBiWorkspace::Name("Sales Workspace".into()),
                model_id: None,
                catalog: None,
            }
        );
        // Power BI's own Copy button leaves the space unescaped.
        let pasted = paste(
            "Data Source=powerbi://api.powerbi.com/v1.0/myorg/Sales Workspace;Initial Catalog=\"Adventure Works\"",
        );
        assert_eq!(pasted.catalog(), Some("Adventure Works"));
        assert!(matches!(
            pasted,
            SemanticModelEndpoint::PowerBi { workspace: PowerBiWorkspace::Name(ref w), .. } if w == "Sales Workspace"
        ));
    }

    #[test]
    fn browser_links_name_the_workspace_and_model() {
        for (link, workspace) in [
            (
                format!(
                    "https://app.powerbi.com/groups/{GROUP}/datasets/{MODEL}/details?experience=power-bi"
                ),
                PowerBiWorkspace::Id(GROUP.into()),
            ),
            (
                format!("https://app.fabric.microsoft.com/groups/{GROUP}/semanticmodels/{MODEL}"),
                PowerBiWorkspace::Id(GROUP.into()),
            ),
            (
                format!("https://app.powerbi.com/groups/me/datasets/{MODEL}/details"),
                PowerBiWorkspace::Mine,
            ),
        ] {
            assert_eq!(
                SemanticModelEndpoint::parse(&link),
                Ok(SemanticModelEndpoint::PowerBi {
                    workspace,
                    model_id: Some(MODEL.into()),
                    catalog: None
                }),
                "{link}"
            );
        }
        let report =
            format!("https://app.powerbi.com/groups/{GROUP}/reports/{MODEL}/ReportSection");
        assert_eq!(SemanticModelEndpoint::parse(&report), Err(E::NotAModelLink));
        // An id that could climb out of the request path is not an id.
        assert_eq!(
            SemanticModelEndpoint::parse(&format!(
                "https://app.powerbi.com/groups/{GROUP}/datasets/..%2F..%2Fadmin"
            )),
            Err(E::NotAModelLink)
        );
    }

    #[test]
    fn analysis_services_http_addresses_need_a_path() {
        let SemanticModelEndpoint::Xmla {
            url,
            plaintext,
            catalog,
            ..
        } = PastedModel::read("Data Source=http://SSAS01/olap/msmdpump.dll;Initial Catalog=AW")
            .endpoint()
            .unwrap()
        else {
            panic!("expected XMLA")
        };
        assert_eq!(url, "http://ssas01/olap/msmdpump.dll");
        assert!(plaintext);
        assert_eq!(catalog.as_deref(), Some("AW"));
        assert_eq!(
            SemanticModelEndpoint::parse("https://ssas01/"),
            Err(E::MissingPath("ssas01".into()))
        );
        assert!(SemanticModelEndpoint::parse("https://u:p@ssas01/olap/msmdpump.dll").is_err());
        assert!(SemanticModelEndpoint::parse("https://ssas01/olap/msmdpump.dll?a=b").is_err());
    }

    #[test]
    fn unsupported_servers_are_refused_with_their_own_reason() {
        let err = |s: &str| SemanticModelEndpoint::parse(s).unwrap_err();
        assert_eq!(err("  "), E::Empty);
        assert_eq!(
            err("asazure://westus.asazure.windows.net/aw"),
            E::AzureAnalysisServices
        );
        assert_eq!(
            err("SSAS01\\TABULAR"),
            E::NativeServer("SSAS01\\TABULAR".into())
        );
        assert_eq!(
            err("localhost:2383"),
            E::NativeServer("localhost:2383".into())
        );
        // Kept as an address, this would show the password and lose the role.
        assert_eq!(
            err("Data Source=https://bi/olap/msmdpump.dll;Password=p;Roles=Reader"),
            E::ConnectionString
        );
        assert_eq!(
            err("powerbi://api.powerbi.com/v1.0/contoso.com/Sales"),
            E::OtherTenant("contoso.com".into())
        );
        for host in [
            "api.powerbigov.us",
            "api.powerbi.com.evil.example",
            "evil.example",
        ] {
            assert_eq!(
                err(&format!("powerbi://{host}/v1.0/myorg/Sales")),
                E::UnsupportedCloud(host.into())
            );
        }
        assert!(matches!(
            err("powerbi://api.powerbi.com/v1.0/myorg"),
            E::Malformed(_)
        ));
        assert!(matches!(err("ftp://ssas01/x"), E::Malformed(_)));
    }

    #[test]
    fn a_token_is_only_minted_for_power_bi() {
        assert!(
            semantic_model_token_scope("powerbi://api.powerbi.com/v1.0/myorg/Sales")
                .unwrap()
                .starts_with("https://analysis.windows.net/powerbi/api/.default")
        );
        assert_eq!(
            semantic_model_token_scope("https://ssas01/olap/msmdpump.dll"),
            None
        );
        assert_eq!(
            semantic_model_token_scope("powerbi://evil.example/v1.0/myorg/Sales"),
            None
        );
    }

    #[test]
    fn only_unmistakable_addresses_are_claimed() {
        assert!(is_semantic_model_address(
            "powerbi://api.powerbi.com/v1.0/myorg/Sales"
        ));
        assert!(is_semantic_model_address(
            "https://ssas01/olap/msmdpump.dll"
        ));
        assert!(!is_semantic_model_address("https://my-db.turso.io/x"));
        assert!(!is_semantic_model_address("ssas01"));
    }

    /// Taken as an address, `;Password=…` would be stored and shown in plain
    /// sight and `;Roles=…` would be lost.
    #[test]
    fn a_connection_string_tail_is_refused_and_never_repeated() {
        for bad in [
            "https://host/olap/msmdpump.dll;Password=hunter2;Roles=West",
            "https://host;Password=hunter2/olap/msmdpump.dll",
            concat!(
                "powerbi://api.powerbi.com/v1.0/myorg/Sales;Pass",
                "word=hunter2;Roles=West"
            ),
            concat!(
                "powerbi://api.powerbi.com/v1.0/x;Pass",
                "word=hunter2/Sales"
            ),
            concat!("powerbi://api.powerbi.com/v1.0/Pass", "word=hunter2/Sales"),
            concat!(
                "powerbi://api.powerbi.com/v1.0/a%3BPass",
                "word%3Dhunter2/Sales"
            ),
            "powerbi://Password=hunter2/v1.0/myorg/Sales",
            "bi;Password=hunter2",
            "\"Data Source=x;Password=hunter2",
            "Data_Source=x,Password=hunter2",
        ] {
            let error = SemanticModelEndpoint::parse(bad).expect_err(bad);
            assert!(!format!("{error} {error:?}").contains("hunter2"), "{error}");
            assert!(!is_semantic_model_address(bad), "{bad}");
        }
        // Written as Power BI writes it, a name may hold either character.
        assert_eq!(
            SemanticModelEndpoint::parse("powerbi://api.powerbi.com/v1.0/myorg/A%3BB%3DC").unwrap(),
            SemanticModelEndpoint::PowerBi {
                workspace: PowerBiWorkspace::Name("A;B=C".into()),
                model_id: None,
                catalog: None,
            }
        );
    }
}
