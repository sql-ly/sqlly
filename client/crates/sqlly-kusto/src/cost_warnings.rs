//! The warning before a Log Analytics query that is billed by the gigabytes
//! it scans, or that reads a very long time range.
//!
//! Basic and Auxiliary tables are billed for all data ingested in the time
//! range of the *request*; a `where` in the query does not lower it
//! (learn.microsoft.com/azure/azure-monitor/logs/basic-logs-query). Table
//! plans are only ever what a workspace reported. When it could not be asked,
//! the cost of a query is unknown, and [`Ask`] decides how often to say so.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use sqlly_core::KustoEndpoint;
use sqlly_core::kusto_endpoint::KustoCloud;
use sqlly_core::kusto_monitor::{
    ArmScope, MonitorApi, MonitorOptions, MonitorScope, scope_from_database, timespan_seconds,
};
use sqlly_lang::kql::directives::normalize;
use sqlly_lang::kql::lexer::{Token, TokenKind, lex};
use uuid::Uuid;

use crate::cost::Decimal;
use crate::metrics::is_workspace;
use crate::monitor;

/// A range longer than this over a billed table is called out as wide.
const WIDE_BILLED_DAYS: u64 = 7;
/// A range longer than this is worth a word even where scans are free.
const WIDE_FREE_DAYS: u64 = 90;

/// A Log Analytics table plan.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TablePlan {
    Analytics,
    Basic,
    Auxiliary,
}

impl TablePlan {
    /// The `plan` property of the workspace Tables API. `None` for a word
    /// this build does not know.
    pub fn parse(text: &str) -> Option<Self> {
        [
            ("Analytics", Self::Analytics),
            ("Basic", Self::Basic),
            ("Auxiliary", Self::Auxiliary),
        ]
        .into_iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(text.trim()))
        .map(|(_, plan)| plan)
    }

    pub fn billed_by_scan(self) -> bool {
        self != Self::Analytics
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableInfo {
    pub name: String,
    pub plan: TablePlan,
    /// Average gigabytes ingested a day, when known.
    pub gb_per_day: Option<Decimal>,
}

/// What a workspace reported about its tables. Leave out a table whose plan
/// is not known.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceTables {
    pub tables: Vec<TableInfo>,
    /// Price of one gigabyte scanned and its currency, when read.
    pub scan_price: Option<(Decimal, String)>,
}

impl WorkspaceTables {
    /// `None` for an empty list: every workspace has tables, so that is no
    /// answer about their plans.
    pub fn from_settings(settings: Vec<monitor::TableSettings>) -> Option<Self> {
        if settings.is_empty() {
            return None;
        }
        let tables = settings
            .into_iter()
            .filter_map(|table| {
                let plan = match table.plan? {
                    monitor::TablePlan::Analytics => TablePlan::Analytics,
                    monitor::TablePlan::Basic => TablePlan::Basic,
                    monitor::TablePlan::Auxiliary => TablePlan::Auxiliary,
                    monitor::TablePlan::Other(_) => return None,
                };
                Some(TableInfo {
                    name: table.table,
                    plan,
                    gb_per_day: None,
                })
            })
            .collect();
        Some(Self {
            tables,
            scan_price: None,
        })
    }
}

/// How a connection names its workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorkspaceName {
    /// The workspace ID, which says nothing about where its resource is.
    Id(String),
    Resource(ArmScope),
}

/// The workspace whose table plans decide what a query costs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BilledWorkspace {
    pub cloud: KustoCloud,
    pub name: WorkspaceName,
}

/// The workspace a connection queries. `None` for everything else: Azure
/// refuses Basic and Auxiliary tables outside a workspace scope, and clusters
/// and Resource Graph do not bill by the scan.
pub fn billed_workspace(server: &str, database: Option<&str>) -> Option<BilledWorkspace> {
    let endpoint = KustoEndpoint::parse(server).ok()?;
    let cloud = endpoint.cloud()?;
    let address = endpoint.monitor?;
    let api = address.host.api;
    if !matches!(api, MonitorApi::LogsQuery | MonitorApi::VirtualCluster) {
        return None;
    }
    let scope = match address.scope {
        MonitorScope::Host => scope_from_database(api, database?).ok()?,
        scope => scope,
    };
    let name = match scope {
        MonitorScope::Workspace(id) => WorkspaceName::Id(id),
        MonitorScope::Arm(scope) if is_workspace(&scope) => WorkspaceName::Resource(scope),
        _ => return None,
    };
    Some(BilledWorkspace { cloud, name })
}

/// What is known about the table plans of a connection's workspace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Plans {
    Reading,
    Known(Arc<WorkspaceTables>),
    /// Azure did not tell. Never the same as "nothing is billed".
    Unreadable,
}

struct Entry {
    workspace: BilledWorkspace,
    read: u64,
    plans: Plans,
}

/// One read of a workspace's plans, to hand its answer in with.
#[derive(Debug)]
pub struct PlanRead {
    connection: Uuid,
    read: u64,
}

static KNOWN: RwLock<BTreeMap<Uuid, Entry>> = RwLock::new(BTreeMap::new());

/// Note that a connection's table plans are being read. What was known
/// before, and the answer to an earlier read, no longer count.
pub fn begin(connection: Uuid, workspace: BilledWorkspace) -> PlanRead {
    static READS: AtomicU64 = AtomicU64::new(0);
    let read = READS.fetch_add(1, Ordering::Relaxed);
    KNOWN
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            connection,
            Entry {
                workspace,
                read,
                plans: Plans::Reading,
            },
        );
    PlanRead { connection, read }
}

/// Make the answer to a read known to the warning; `None` when Azure did not
/// tell. False when the connection was forgotten or read again meanwhile, and
/// the answer is dropped.
pub fn publish(read: PlanRead, tables: Option<WorkspaceTables>) -> bool {
    let mut known = KNOWN
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(entry) = known
        .get_mut(&read.connection)
        .filter(|entry| entry.read == read.read)
    else {
        return false;
    };
    entry.plans = match tables {
        Some(tables) => Plans::Known(Arc::new(tables)),
        None => Plans::Unreadable,
    };
    true
}

/// Drop what is known about a connection that was closed, changed or deleted.
pub fn forget(connection: Uuid) {
    KNOWN
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(&connection);
}

/// `None` when nothing was read for this connection, or only for another
/// workspace.
pub fn known(connection: Uuid, workspace: &BilledWorkspace) -> Option<Plans> {
    KNOWN
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&connection)
        .filter(|entry| entry.workspace == *workspace)
        .map(|entry| entry.plans.clone())
}

/// How often to ask about a query while its workspace's plans are unknown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// It reads no table, or the driver refuses it before sending it.
    Never,
    /// It may read a billed table.
    OncePerConnection,
    /// It is sent to the endpoint that exists for billed tables.
    EveryQuery,
}

pub fn ask_without_plans(kql: &str) -> Ask {
    let Ok(options) = MonitorOptions::read(kql) else {
        return Ask::Never;
    };
    let normalized = normalize(kql);
    let first = lex(&normalized)
        .into_iter()
        .find(|token| !token.kind.is_trivia());
    match first {
        None => Ask::Never,
        // A management command.
        Some(token) if token.text(&normalized).starts_with('.') => Ask::Never,
        Some(_) if options.search => Ask::EveryQuery,
        Some(_) => Ask::OncePerConnection,
    }
}

/// Days in the `// sqlly timespan` line above a query, which the driver sends
/// with the request.
fn request_days(kql: &str) -> Option<Decimal> {
    let timespan = MonitorOptions::read(kql).ok()?.timespan?;
    Decimal::whole(timespan_seconds(&timespan)?).over(Decimal::whole(86_400))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanRange {
    /// The time range sent with the request: what the bill is based on.
    Request(Decimal),
    /// Only a filter in the query text was found. The bill may cover more.
    FilterOnly(Decimal),
    Unknown,
}

impl ScanRange {
    fn days(self) -> Option<Decimal> {
        match self {
            Self::Request(days) | Self::FilterOnly(days) => Some(days),
            Self::Unknown => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScanWarning {
    /// Tables billed by the gigabyte scanned, in query order. Empty when the
    /// warning is only about a long range.
    pub billed: Vec<(String, TablePlan)>,
    pub range: ScanRange,
    /// The range is long, or has no known end.
    pub wide: bool,
    /// Gigabytes the billed tables take in a day, only when all are known.
    pub gb_per_day: Option<Decimal>,
    /// Gigabytes billed, only when the request's own range is known too.
    pub gb: Option<Decimal>,
    /// What those gigabytes cost, and the currency.
    pub cost: Option<(Decimal, String)>,
}

/// What to say before running `kql`; `None` when there is nothing to say.
pub fn assess(kql: &str, workspace: &WorkspaceTables) -> Option<ScanWarning> {
    let request_days = request_days(kql);
    let kql = &*normalize(kql);
    let tokens: Vec<Token> = lex(kql)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    let used = tables_used(kql, &tokens, workspace);
    if used.is_empty() {
        return None;
    }
    let range = match (request_days, filter_days(kql, &tokens)) {
        (Some(days), _) => ScanRange::Request(days),
        (None, Some(days)) => ScanRange::FilterOnly(days),
        (None, None) => ScanRange::Unknown,
    };
    let billed: Vec<&TableInfo> = used
        .into_iter()
        .filter(|t| t.plan.billed_by_scan())
        .collect();
    let longer = |days| range.days().is_some_and(|d| d > Decimal::whole(days));
    if billed.is_empty() && !longer(WIDE_FREE_DAYS) {
        return None;
    }
    let gb_per_day = billed
        .iter()
        .try_fold(Decimal::ZERO, |sum, t| sum.plus(t.gb_per_day?))
        .filter(|_| !billed.is_empty());
    let gb = match range {
        ScanRange::Request(days) => gb_per_day.and_then(|gb| gb.times(days)),
        _ => None,
    };
    let cost = gb
        .zip(workspace.scan_price.as_ref())
        .and_then(|(gb, (price, currency))| Some((gb.times(*price)?, currency.clone())));
    Some(ScanWarning {
        wide: range == ScanRange::Unknown || longer(WIDE_BILLED_DAYS),
        billed: billed.iter().map(|t| (t.name.clone(), t.plan)).collect(),
        range,
        gb_per_day,
        gb,
        cost,
    })
}

/// The bare name in a token: `Name`, or the string of `['Name']`.
fn name_at<'a>(kql: &'a str, tokens: &[Token], at: usize) -> Option<(&'a str, usize)> {
    let token = tokens.get(at)?;
    if token.kind == TokenKind::Ident {
        return Some((token.text(kql), at + 1));
    }
    let quoted = tokens.get(at + 1)?;
    if token.kind != TokenKind::LBracket
        || quoted.kind != TokenKind::String
        || tokens.get(at + 2)?.kind != TokenKind::RBracket
    {
        return None;
    }
    let text = quoted.text(kql);
    Some((text.get(1..text.len().checked_sub(1)?)?, at + 3))
}

/// Known tables `kql` reads from this workspace. A name reached through
/// `workspace("…").` or `database("…").` belongs elsewhere, where its plan
/// is not known.
fn tables_used<'a>(
    kql: &str,
    tokens: &[Token],
    workspace: &'a WorkspaceTables,
) -> Vec<&'a TableInfo> {
    let mut used: Vec<&TableInfo> = Vec::new();
    for at in 0..tokens.len() {
        let Some((name, next)) = name_at(kql, tokens, at) else {
            continue;
        };
        let elsewhere_or_column = at.checked_sub(1).is_some_and(|i| {
            let before = &tokens[i];
            // `let x = Table` reads the table.
            let bound_by_let = before.text(kql) == "="
                && i.checked_sub(2)
                    .is_some_and(|i| tokens[i].text(kql) == "let");
            match before.kind {
                _ if bound_by_let => false,
                TokenKind::Dot | TokenKind::Op | TokenKind::Pipe => true,
                // A bracket after a name indexes it.
                TokenKind::Ident if tokens[at].kind == TokenKind::LBracket => true,
                TokenKind::Ident => {
                    matches!(
                        before.text(kql),
                        "let" | "by" | "where" | "on" | "extend" | "project"
                    )
                }
                _ => false,
            }
        });
        let after = tokens.get(next);
        let named_or_called = after.is_some_and(|t| {
            t.kind == TokenKind::LParen || (t.kind == TokenKind::Op && t.text(kql) == "=")
        });
        if elsewhere_or_column || named_or_called {
            continue;
        }
        // `union Container*` reads every table that starts so.
        let prefix = after.is_some_and(|t| {
            t.kind == TokenKind::Op && t.text(kql) == "*" && t.start == tokens[next - 1].end
        });
        for table in &workspace.tables {
            let reads = table.name == name || (prefix && table.name.starts_with(name));
            if reads && !used.iter().any(|t| t.name == table.name) {
                used.push(table);
            }
        }
    }
    used
}

/// The longest `ago(…)` in the query, in days. A longer look-back wins
/// because each branch of a union has its own.
fn filter_days(kql: &str, tokens: &[Token]) -> Option<Decimal> {
    tokens
        .windows(4)
        .filter(|w| {
            w[0].kind == TokenKind::Ident
                && w[0].text(kql) == "ago"
                && w[1].kind == TokenKind::LParen
                && w[2].kind == TokenKind::Number
                && w[3].kind == TokenKind::RParen
        })
        .filter_map(|w| span_days(w[2].text(kql)))
        .max()
}

/// Days in a timespan literal such as `7d` or `1.5h`.
fn span_days(text: &str) -> Option<Decimal> {
    let unit_at = text.find(|c: char| c.is_ascii_alphabetic())?;
    let (number, unit) = text.split_at(unit_at);
    let per_day = match unit.to_ascii_lowercase().as_str() {
        "d" | "day" | "days" => 1,
        "h" | "hr" | "hrs" | "hour" | "hours" => 24,
        "m" | "min" | "minute" | "minutes" => 1_440,
        "s" | "sec" | "second" | "seconds" => 86_400,
        _ => return None,
    };
    Decimal::parse(number)?.over(Decimal::whole(per_day))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        Decimal::parse(text).unwrap()
    }

    fn workspace() -> WorkspaceTables {
        let table = |name: &str, plan, gb: Option<&str>| TableInfo {
            name: name.to_string(),
            plan,
            gb_per_day: gb.map(d),
        };
        WorkspaceTables {
            tables: vec![
                table("ContainerLogV2", TablePlan::Basic, Some("100")),
                table("Audit_CL", TablePlan::Auxiliary, Some("400")),
                table("Quiet_CL", TablePlan::Basic, None),
                table("AppRequests", TablePlan::Analytics, Some("500")),
            ],
            scan_price: Some((d("0.005"), "USD".to_string())),
        }
    }

    #[test]
    fn bills_like_the_documented_example() {
        let kql = "// sqlly timespan: P3D\nunion ContainerLogV2, Audit_CL, AppRequests | where TimeGenerated > ago(1h)";
        let warning = assess(kql, &workspace()).unwrap();
        // 300 and 1,200 GB; the Analytics table is free, the filter is not a saving.
        assert_eq!(warning.gb, Some(d("1500")));
        assert_eq!(warning.cost, Some((d("7.5"), "USD".to_string())));
        assert_eq!(warning.range, ScanRange::Request(d("3")));
        assert_eq!(warning.billed.len(), 2);
        assert!(!warning.wide);
    }

    #[test]
    fn stays_quiet_when_plans_are_not_known_or_free() {
        assert_eq!(assess("ContainerLogV2", &WorkspaceTables::default()), None);
        assert_eq!(assess("AppRequests | take 5", &workspace()), None);
        assert_eq!(assess("Unlisted_CL | take 5", &workspace()), None);
        for elsewhere in [
            "workspace('other').ContainerLogV2 | take 5",
            "AppRequests | where Source == ContainerLogV2",
            "AppRequests | extend x = 'ContainerLogV2' // ContainerLogV2",
            "AppRequests | summarize count() by ContainerLogV2",
            "let ContainerLogV2 = 5; AppRequests | take 5",
        ] {
            assert_eq!(assess(elsewhere, &workspace()), None, "{elsewhere}");
        }
    }

    #[test]
    fn finds_tables_wherever_a_query_reads_them() {
        for kql in [
            "ContainerLogV2",
            "['ContainerLogV2'] | take 1",
            "AppRequests | join kind=inner (ContainerLogV2 | take 5) on Id",
            "AppRequests | join kind=inner ContainerLogV2 on Id",
            "let x = ContainerLogV2 | take 5; x",
            "let x = 5;\nContainerLogV2 | take x",
            "union withsource=T AppRequests, ContainerLogV2",
            "union Container* | count",
        ] {
            let warning = assess(kql, &workspace()).unwrap_or_else(|| panic!("{kql}"));
            assert_eq!(
                warning.billed,
                [("ContainerLogV2".to_string(), TablePlan::Basic)],
                "{kql}"
            );
        }
    }

    #[test]
    fn an_unknown_range_or_size_never_becomes_a_figure() {
        let workspace = workspace();
        let quiet = assess("// sqlly timespan: P3D\nQuiet_CL | take 1", &workspace).unwrap();
        assert_eq!((quiet.gb, quiet.cost), (None, None));
        let filtered = assess("ContainerLogV2 | where T > ago(12h)", &workspace).unwrap();
        assert_eq!(filtered.range, ScanRange::FilterOnly(d("0.5")));
        assert_eq!(filtered.gb, None);
        assert_eq!(filtered.gb_per_day, Some(d("100")));
        let open = assess("ContainerLogV2 | take 1", &workspace).unwrap();
        assert_eq!(open.range, ScanRange::Unknown);
        assert!(open.wide);
    }

    #[test]
    fn a_very_long_range_is_worth_a_word_even_when_free() {
        let workspace = workspace();
        let warning = assess("AppRequests | where T > ago(365d)", &workspace).unwrap();
        assert!(warning.wide && warning.billed.is_empty());
        assert_eq!((warning.gb_per_day, warning.gb), (None, None));
        assert_eq!(assess("AppRequests | where T > ago(30d)", &workspace), None);
    }

    const GUID: &str = "11111111-2222-3333-4444-555555555555";

    fn by_id(id: &str) -> BilledWorkspace {
        billed_workspace("https://api.loganalytics.azure.com", Some(id)).unwrap()
    }

    #[test]
    fn plans_belong_to_the_connection_and_workspace_that_reported_them() {
        let (one, other) = (Uuid::from_u128(0xC057_0001), Uuid::from_u128(0xC057_0002));
        let here = by_id(GUID);
        let read = begin(one, here.clone());
        assert_eq!(known(one, &here), Some(Plans::Reading));
        assert!(publish(read, Some(workspace())));
        assert_eq!(known(one, &here), Some(Plans::Known(Arc::new(workspace()))));
        assert_eq!(known(other, &here), None);
        assert_eq!(known(one, &by_id("DEMO_WORKSPACE")), None);
        forget(one);
        assert_eq!(known(one, &here), None);
    }

    #[test]
    fn a_late_answer_does_not_bring_back_a_closed_connection() {
        let connection = Uuid::from_u128(0xC057_0003);
        let here = by_id(GUID);
        let closed = begin(connection, here.clone());
        forget(connection);
        assert!(!publish(closed, Some(workspace())));
        assert_eq!(known(connection, &here), None);
        let old = begin(connection, here.clone());
        let new = begin(connection, here.clone());
        assert!(!publish(old, Some(workspace())));
        assert!(publish(new, None));
        assert_eq!(known(connection, &here), Some(Plans::Unreadable));
        forget(connection);
    }

    #[test]
    fn only_a_workspace_is_asked_for_its_plans() {
        let resource = format!(
            "/subscriptions/{GUID}/resourceGroups/rg/providers/Microsoft.OperationalInsights/workspaces/contoso"
        );
        let of = |server: &str| billed_workspace(server, None);
        assert_eq!(
            of(&format!("https://api.loganalytics.us/v1/workspaces/{GUID}")),
            Some(BilledWorkspace {
                cloud: KustoCloud::UsGovernment,
                name: WorkspaceName::Id(GUID.to_string()),
            })
        );
        for host in [
            "https://api.loganalytics.azure.com/v1",
            "https://ade.loganalytics.io",
        ] {
            assert!(
                matches!(
                    of(&format!("{host}{resource}")),
                    Some(BilledWorkspace {
                        cloud: KustoCloud::Public,
                        name: WorkspaceName::Resource(_),
                    })
                ),
                "{host}"
            );
        }
        for server in [
            "https://help.kusto.windows.net".to_string(),
            "https://management.azure.com".to_string(),
            format!("https://ade.loganalytics.io/subscriptions/{GUID}"),
            format!("https://api.applicationinsights.io/v1/apps/{GUID}"),
            "https://api.loganalytics.azure.com".to_string(),
        ] {
            assert_eq!(of(&server), None, "{server}");
        }
    }

    #[test]
    fn unknown_plans_are_asked_about_and_never_taken_for_free() {
        assert_eq!(ask_without_plans("T | take 1"), Ask::OncePerConnection);
        let search = "// sqlly timespan: P1D\n// sqlly endpoint: search\nT";
        assert_eq!(ask_without_plans(search), Ask::EveryQuery);
        for nothing in [
            "",
            "// only a note",
            ".show tables",
            "// sqlly timespan: soon\nT",
        ] {
            assert_eq!(ask_without_plans(nothing), Ask::Never, "{nothing}");
        }
        assert_eq!(WorkspaceTables::from_settings(Vec::new()), None);
    }

    #[test]
    fn the_plans_azure_lists_reach_the_question() {
        let reply = serde_json::json!({"value": [
            {"name": "ContainerLogV2", "properties": {"plan": "Basic"}},
            {"name": "Audit_CL", "properties": {"plan": "Auxiliary"}},
            {"name": "AppRequests", "properties": {"plan": "Analytics"}},
            {"name": "New_CL", "properties": {"plan": "Lake"}}
        ]});
        let settings = monitor::read_table_settings(&reply).unwrap();
        let tables = WorkspaceTables::from_settings(settings).unwrap();
        let kql = "// sqlly timespan: PT12H\nContainerLogV2 | union Audit_CL, AppRequests";
        let warning = assess(kql, &tables).unwrap();
        assert_eq!(warning.range, ScanRange::Request(d("0.5")));
        assert_eq!(
            warning.billed,
            [
                ("ContainerLogV2".to_string(), TablePlan::Basic),
                ("Audit_CL".to_string(), TablePlan::Auxiliary),
            ]
        );
        assert_eq!(
            (warning.gb, warning.cost),
            (None, None),
            "sizes are unknown"
        );
        assert_eq!(assess("AppRequests | take 1", &tables), None);
    }

    #[test]
    fn plan_names() {
        assert_eq!(TablePlan::parse("basic"), Some(TablePlan::Basic));
        assert_eq!(TablePlan::parse("Lake"), None);
    }
}
