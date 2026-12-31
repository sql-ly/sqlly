//! How exposed and how protected a cluster is, from its Azure resource, and
//! the reviewed purge script.
//!
//! Every line has three answers. A property the resource did not report is
//! [`Answer::Unknown`], never the documented default: an older API version
//! leaves properties out rather than sending the default.

use serde_json::Value;

use crate::RawTable;
use crate::policies::field;
use crate::policies::script::{comment, literal, name};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    Yes,
    No,
    Unknown(Why),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    /// The resource came back without this property.
    NotReported,
    /// A value SQLLY does not know.
    NotRecognised,
    /// A network security perimeter decides, outside this resource.
    Perimeter,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Check {
    PublicNetwork,
    IpAllowList,
    PrivateEndpoints,
    OutboundRestricted,
    TrustedTenants,
    DiskEncryption,
    DoubleEncryption,
    CustomerKey,
    Purge,
    AutoStop,
    StreamingIngest,
    VirtualNetwork,
}

impl Check {
    /// Whether `answer` is the safer one, for colour. `None` where neither
    /// is: purge and auto-stop are choices, not protections.
    pub fn is_good(self, answer: Answer) -> Option<bool> {
        let yes = match answer {
            Answer::Yes => true,
            Answer::No => false,
            Answer::Unknown(_) => return None,
        };
        match self {
            Self::PublicNetwork | Self::TrustedTenants => Some(!yes),
            Self::IpAllowList
            | Self::PrivateEndpoints
            | Self::OutboundRestricted
            | Self::DiskEncryption
            | Self::DoubleEncryption
            | Self::CustomerKey => Some(yes),
            Self::Purge | Self::AutoStop | Self::StreamingIngest | Self::VirtualNetwork => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub check: Check,
    pub answer: Answer,
    /// Values from the resource: addresses, tenants, a key vault.
    pub details: Vec<String>,
}

fn strings(json: Option<&Value>, key: Option<&str>) -> Option<Vec<String>> {
    json?
        .as_array()?
        .iter()
        .map(|item| {
            let text = match key {
                Some(key) => field(item, key)?,
                None => item,
            };
            Some(text.as_str()?.to_string())
        })
        .collect()
}

/// The posture lines of a `Microsoft.Kusto/clusters` resource. `None` when
/// `resource` is not one.
pub fn lines(resource: &Value) -> Option<Vec<Line>> {
    let kind = field(resource, "type")?.as_str()?;
    if !kind.eq_ignore_ascii_case("Microsoft.Kusto/clusters") {
        return None;
    }
    let properties = field(resource, "properties").filter(|p| p.is_object())?;
    let get = |name: &str| field(properties, name);
    let line = |check, answer, details| Line {
        check,
        answer,
        details,
    };
    let word = |check, name: &str, yes: &str, no: &str| {
        let value = get(name).and_then(Value::as_str);
        let answer = match value {
            None => Answer::Unknown(Why::NotReported),
            Some(v) if v.eq_ignore_ascii_case(yes) => Answer::Yes,
            Some(v) if v.eq_ignore_ascii_case(no) => Answer::No,
            Some(v) if v.eq_ignore_ascii_case("SecuredByPerimeter") => {
                Answer::Unknown(Why::Perimeter)
            }
            Some(_) => Answer::Unknown(Why::NotRecognised),
        };
        line(
            check,
            answer,
            value.map(str::to_string).into_iter().collect(),
        )
    };
    let flag = |check, name: &str| {
        let answer = match get(name) {
            None | Some(Value::Null) => Answer::Unknown(Why::NotReported),
            Some(Value::Bool(true)) => Answer::Yes,
            Some(Value::Bool(false)) => Answer::No,
            Some(_) => Answer::Unknown(Why::NotRecognised),
        };
        line(check, answer, Vec::new())
    };
    // An empty list is an answer; a missing one is not.
    let list = |check, name: &str, key: Option<&str>| match get(name) {
        None | Some(Value::Null) => line(check, Answer::Unknown(Why::NotReported), Vec::new()),
        present => match strings(present, key) {
            None => line(check, Answer::Unknown(Why::NotRecognised), Vec::new()),
            Some(items) if items.is_empty() => line(check, Answer::No, items),
            Some(items) => line(check, Answer::Yes, items),
        },
    };

    let mut outbound = word(
        Check::OutboundRestricted,
        "restrictOutboundNetworkAccess",
        "Enabled",
        "Disabled",
    );
    outbound
        .details
        .extend(strings(get("allowedFqdnList"), None).unwrap_or_default());

    let endpoints = match get("privateEndpointConnections") {
        None | Some(Value::Null) => line(
            Check::PrivateEndpoints,
            Answer::Unknown(Why::NotReported),
            Vec::new(),
        ),
        Some(Value::Array(items)) => {
            let status = |item: &Value| -> Option<String> {
                let state = field(
                    field(item, "properties")?,
                    "privateLinkServiceConnectionState",
                )?;
                Some(field(state, "status")?.as_str()?.to_string())
            };
            let details: Vec<String> = items
                .iter()
                .map(|item| {
                    let name = field(item, "name").and_then(Value::as_str).unwrap_or("?");
                    match status(item) {
                        Some(status) => format!("{name}: {status}"),
                        None => name.to_string(),
                    }
                })
                .collect();
            let approved =
                |item: &Value| status(item).is_some_and(|s| s.eq_ignore_ascii_case("Approved"));
            let answer = if items.iter().any(approved) {
                Answer::Yes
            } else if items.iter().all(|item| status(item).is_some()) {
                // Pending and rejected connections carry no traffic.
                Answer::No
            } else {
                Answer::Unknown(Why::NotRecognised)
            };
            line(Check::PrivateEndpoints, answer, details)
        }
        Some(_) => line(
            Check::PrivateEndpoints,
            Answer::Unknown(Why::NotRecognised),
            Vec::new(),
        ),
    };

    // The resource omits this object unless a key vault is set, so only its
    // presence says anything for certain.
    let customer_key = match get("keyVaultProperties") {
        Some(Value::Object(_)) => {
            let uri = get("keyVaultProperties")
                .and_then(|key| field(key, "keyVaultUri"))
                .and_then(Value::as_str)
                .filter(|uri| !uri.is_empty());
            match uri {
                Some(uri) => line(Check::CustomerKey, Answer::Yes, vec![uri.to_string()]),
                None => line(Check::CustomerKey, Answer::No, Vec::new()),
            }
        }
        _ => line(
            Check::CustomerKey,
            Answer::Unknown(Why::NotReported),
            Vec::new(),
        ),
    };
    let network = match get("virtualNetworkConfiguration") {
        Some(Value::Object(_)) => {
            let subnet = get("virtualNetworkConfiguration")
                .and_then(|n| field(n, "subnetId"))
                .and_then(Value::as_str);
            line(
                Check::VirtualNetwork,
                Answer::Yes,
                subnet.map(str::to_string).into_iter().collect(),
            )
        }
        _ => line(
            Check::VirtualNetwork,
            Answer::Unknown(Why::NotReported),
            Vec::new(),
        ),
    };

    Some(vec![
        word(
            Check::PublicNetwork,
            "publicNetworkAccess",
            "Enabled",
            "Disabled",
        ),
        list(Check::IpAllowList, "allowedIpRangeList", None),
        endpoints,
        outbound,
        list(
            Check::TrustedTenants,
            "trustedExternalTenants",
            Some("value"),
        ),
        flag(Check::DiskEncryption, "enableDiskEncryption"),
        flag(Check::DoubleEncryption, "enableDoubleEncryption"),
        customer_key,
        flag(Check::Purge, "enablePurge"),
        flag(Check::AutoStop, "enableAutoStop"),
        flag(Check::StreamingIngest, "enableStreamingIngest"),
        network,
    ])
}

/// Every tenant is trusted, which the resource writes as `*`.
pub fn trusts_every_tenant(line: &Line) -> bool {
    line.check == Check::TrustedTenants && line.details.iter().any(|tenant| tenant == "*")
}

/// The management URL of a cluster. `None` for an ID that is not one: the
/// request carries a token, so nothing else may be put in its path.
pub fn resource_url(base: &str, id: &str, api_version: &str) -> Option<String> {
    let parts: Vec<&str> = id.strip_prefix('/')?.split('/').collect();
    let [
        subscriptions,
        subscription,
        groups,
        group,
        providers,
        provider,
        clusters,
        cluster,
    ] = parts[..]
    else {
        return None;
    };
    let plain = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '(' | ')'))
    };
    let shape = subscriptions.eq_ignore_ascii_case("subscriptions")
        && groups.eq_ignore_ascii_case("resourceGroups")
        && providers.eq_ignore_ascii_case("providers")
        && provider.eq_ignore_ascii_case("Microsoft.Kusto")
        && clusters.eq_ignore_ascii_case("clusters");
    (shape && [subscription, group, cluster].into_iter().all(plain))
        .then(|| format!("{base}{id}?api-version={api_version}"))
}

/// One callout rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Callout {
    pub kind: String,
    pub pattern: String,
    pub allowed: Option<bool>,
}

pub fn callouts(json: &Value) -> Option<Vec<Callout>> {
    json.as_array()?
        .iter()
        .map(|item| {
            Some(Callout {
                kind: field(item, "CalloutType")?.as_str()?.to_string(),
                pattern: field(item, "CalloutUriRegex")?.as_str()?.to_string(),
                allowed: field(item, "CanCall").and_then(Value::as_bool),
            })
        })
        .collect()
}

impl Callout {
    /// Allows any address of its kind.
    pub fn is_open(&self) -> bool {
        self.allowed == Some(true)
            && matches!(
                self.pattern.trim(),
                "*" | ".*" | "^.*" | ".*$" | "^.*$" | ".+" | "^.+$" | ""
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Purge {
    pub database: String,
    pub table: String,
    pub materialized_view: bool,
    /// What follows `where`.
    pub predicate: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PurgeProblem {
    NoTable,
    NoPredicate,
    /// Only one `where` is allowed, with nothing after it.
    NotOnePredicate,
    /// The predicate may not depend on when or where a row was stored.
    Forbidden(&'static str),
    /// It names no column, so it picks every row or none.
    MatchesEverything,
}

/// The sentences of a purge script, already in the user's language.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PurgeWords {
    pub intro: Vec<String>,
    /// Above the second step.
    pub second_step: String,
    /// Stands where the token goes.
    pub token: String,
}

impl Purge {
    pub fn check(&self) -> Result<(), PurgeProblem> {
        if self.table.trim().is_empty() {
            return Err(PurgeProblem::NoTable);
        }
        let mut code = String::new();
        let mut quote = None;
        let mut chars = self.predicate.chars().peekable();
        while let Some(c) = chars.next() {
            match quote {
                Some(_) if c == '\\' => {
                    chars.next();
                }
                Some(open) => {
                    if c == open {
                        quote = None;
                    }
                }
                None if c == '\'' || c == '"' => {
                    quote = Some(c);
                    code.push(' ');
                }
                None if c == '/' && chars.peek() == Some(&'/') => {
                    return Err(PurgeProblem::NotOnePredicate);
                }
                None => code.push(c),
            }
        }
        if code.trim().is_empty() && quote.is_none() {
            return Err(PurgeProblem::NoPredicate);
        }
        let mut depth = 0i32;
        for c in code.chars() {
            depth += match c {
                '(' | '[' => 1,
                ')' | ']' => -1,
                '|' | ';' => return Err(PurgeProblem::NotOnePredicate),
                _ => 0,
            };
            if depth < 0 {
                return Err(PurgeProblem::NotOnePredicate);
            }
        }
        if depth != 0 || quote.is_some() {
            return Err(PurgeProblem::NotOnePredicate);
        }
        let code = code.to_ascii_lowercase();
        let words: Vec<&str> = code
            .split(|c: char| !c.is_alphanumeric() && c != '_')
            .filter(|w| !w.is_empty())
            .collect();
        for word in ["ingestion_time", "extent_id"] {
            if words.contains(&word) {
                return Err(PurgeProblem::Forbidden(word));
            }
        }
        let constant = |w: &&str| {
            matches!(*w, "true" | "false" | "and" | "or" | "not")
                || w.chars().all(|c| c.is_ascii_digit())
        };
        // `['a column']` leaves its brackets behind when the name is blanked.
        if words.iter().all(constant) && !code.contains('[') {
            return Err(PurgeProblem::MatchesEverything);
        }
        Ok(())
    }

    fn filter(&self) -> String {
        let lines: Vec<&str> = self
            .predicate
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        format!("where {}", lines.join(" "))
    }

    /// How many rows the predicate picks, to compare with what the purge
    /// itself reports.
    pub fn count_query(&self) -> Result<String, PurgeProblem> {
        self.check()?;
        let source = if self.materialized_view {
            format!("materialized_view({})", literal(&self.table))
        } else {
            name(&self.table)
        };
        Ok(format!(
            "{source}\n| {}\n| summarize Records = count()",
            self.filter()
        ))
    }

    fn command(&self, options: &str) -> String {
        let kind = if self.materialized_view {
            "materialized-view"
        } else {
            "table"
        };
        format!(
            ".purge {kind} {} records in database {}{options} <| {}",
            name(&self.table),
            name(&self.database),
            self.filter()
        )
    }

    /// The two-step purge. Only the first step can run: it deletes nothing
    /// and returns the token the second, commented out, needs.
    pub fn script(&self, words: &PurgeWords) -> Result<String, PurgeProblem> {
        self.check()?;
        let token = words.token.replace(['\'', '\\'], "");
        let second = self.command(&format!(" with (verificationtoken = h'{token}')"));
        Ok(format!(
            "{}\n\n{}\n\n{}\n",
            comment(&words.intro.join("\n")),
            self.command(""),
            comment(&format!("{}\n{second}", words.second_step))
        ))
    }
}

/// The number from [`Purge::count_query`].
pub fn parse_count(table: &RawTable) -> Option<i64> {
    table.integer(0, &["Records"])
}

/// The data-management address of a cluster, where purge commands go.
/// `None` for an address that is not an Azure cluster's.
pub fn ingest_url(host: &str) -> Option<String> {
    let host = host.trim().to_ascii_lowercase();
    if host.starts_with("ingest-") {
        return Some(format!("https://{host}"));
    }
    let (cluster, rest) = host.split_once('.')?;
    (!cluster.is_empty() && rest.contains("kusto.")).then(|| format!("https://ingest-{host}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policies::script::tests::live;
    use serde_json::json;

    fn answers(properties: Value) -> Vec<Line> {
        lines(&json!({ "type": "Microsoft.Kusto/Clusters", "properties": properties }))
            .expect("a cluster")
    }

    fn answer(lines: &[Line], check: Check) -> Answer {
        lines
            .iter()
            .find(|line| line.check == check)
            .expect("line")
            .answer
    }

    #[test]
    fn a_property_that_was_not_reported_is_unknown_not_its_default() {
        for line in answers(json!({})) {
            assert_eq!(
                line.answer,
                Answer::Unknown(Why::NotReported),
                "{:?}",
                line.check
            );
            assert_eq!(line.check.is_good(line.answer), None);
        }
        assert_eq!(lines(&json!({ "properties": {} })), None);
        assert_eq!(
            lines(&json!({ "type": "Microsoft.Storage/x", "properties": {} })),
            None
        );
    }

    #[test]
    fn reported_values_become_answers() {
        let lines = answers(json!({
            "publicNetworkAccess": "SecuredByPerimeter",
            "allowedIpRangeList": [],
            "restrictOutboundNetworkAccess": "Enabled",
            "allowedFqdnList": ["a.example"],
            "trustedExternalTenants": [{ "value": "*" }],
            "enableDiskEncryption": false,
            "enableDoubleEncryption": "maybe",
            "keyVaultProperties": { "keyVaultUri": "https://v" },
            "privateEndpointConnections": [{
                "name": "p",
                "properties": { "privateLinkServiceConnectionState": { "status": "Pending" } }
            }]
        }));
        for (check, expected) in [
            (Check::PublicNetwork, Answer::Unknown(Why::Perimeter)),
            (Check::IpAllowList, Answer::No),
            (Check::OutboundRestricted, Answer::Yes),
            (Check::TrustedTenants, Answer::Yes),
            (Check::DiskEncryption, Answer::No),
            (Check::DoubleEncryption, Answer::Unknown(Why::NotRecognised)),
            (Check::CustomerKey, Answer::Yes),
            (Check::PrivateEndpoints, Answer::No),
        ] {
            assert_eq!(answer(&lines, check), expected, "{check:?}");
        }
        assert!(lines.iter().any(trusts_every_tenant));
    }

    #[test]
    fn a_token_only_goes_to_a_cluster_address() {
        let id = "/subscriptions/s/resourceGroups/g (x)/providers/Microsoft.Kusto/clusters/c";
        assert_eq!(resource_url("https://arm", id, "v"), None);
        let id = id.replace(" (x)", "(x)");
        assert_eq!(
            resource_url("https://arm", &id, "v"),
            Some(format!("https://arm{id}?api-version=v"))
        );
        for bad in [
            "https://evil/subscriptions/s",
            "/subscriptions/s/resourceGroups/../providers/Microsoft.Kusto/clusters/c",
            "/subscriptions/s/resourceGroups/g/providers/Microsoft.Kusto/clusters/c?x=1",
            "/subscriptions/s/resourceGroups/g/providers/Microsoft.Kusto/clusters/c/stop",
            "@evil/subscriptions/s/resourceGroups/g/providers/Microsoft.Kusto/clusters/c",
        ] {
            assert_eq!(resource_url("https://arm", bad, "v"), None, "{bad}");
        }
    }

    fn purge(predicate: &str) -> Purge {
        Purge {
            database: "D".into(),
            table: "T".into(),
            materialized_view: false,
            predicate: predicate.into(),
        }
    }

    #[test]
    fn a_purge_script_can_only_run_its_first_step() {
        let purge = purge("UserId == 'x|y'\n\n and Day < 3");
        let script = purge
            .script(&PurgeWords {
                intro: vec!["Step one".into()],
                second_step: "Step two".into(),
                token: "TOKEN' //".into(),
            })
            .expect("script");
        assert_eq!(
            live(&script),
            [".purge table ['T'] records in database ['D'] <| where UserId == 'x|y' and Day < 3"]
        );
        assert!(script.contains("// .purge table ['T'] records in database ['D'] with (verificationtoken = h'TOKEN //') <| where"));
    }

    #[test]
    fn a_predicate_is_one_condition_on_the_data() {
        use PurgeProblem as P;
        for (predicate, problem) in [
            ("  ", P::NoPredicate),
            ("a == 1 | take 5", P::NotOnePredicate),
            ("a == 1; .drop table T", P::NotOnePredicate),
            ("a == 'x", P::NotOnePredicate),
            ("a == 1) or (b == 2", P::NotOnePredicate),
            ("a == 1 // or not", P::NotOnePredicate),
            ("ingestion_time() < ago(1d)", P::Forbidden("ingestion_time")),
            ("true", P::MatchesEverything),
            ("1 == 1", P::MatchesEverything),
        ] {
            assert_eq!(purge(predicate).check(), Err(problem), "{predicate}");
        }
        assert_eq!(purge("['my col'] == 1").check(), Ok(()));
    }

    #[test]
    fn purge_commands_go_to_the_ingestion_address() {
        assert_eq!(
            ingest_url("Mine.westus.kusto.windows.net").as_deref(),
            Some("https://ingest-mine.westus.kusto.windows.net")
        );
        assert_eq!(ingest_url("localhost"), None);
        assert_eq!(ingest_url("10.0.0.1"), None);
    }

    #[test]
    fn open_callouts_stand_out() {
        let rules = callouts(&json!([
            { "CalloutType": "webapi", "CalloutUriRegex": ".*", "CanCall": true },
            { "CalloutType": "sql", "CalloutUriRegex": ".*", "CanCall": false }
        ]))
        .expect("rules");
        assert!(rules[0].is_open());
        assert!(!rules[1].is_open());
        assert_eq!(callouts(&json!([{ "CalloutType": "sql" }])), None);
    }
}
