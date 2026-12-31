//! Which service a KQL query is headed for. They share a language but not a
//! feature set: Log Analytics has no `cluster()`, Resource Graph no `mv-apply`.
//!
//! What each service accepts is [`KqlDialect::support`], a table of what
//! Microsoft's documentation says, with the page each entry comes from:
//!
//! | service | what the page says | page |
//! |---|---|---|
//! | Log Analytics, Application Insights, Sentinel | statements, functions and plugins "not supported in Azure Monitor"; `workspace()`, `app()` and `resource()` exist only there | [`AZURE_MONITOR_PAGE`] |
//! | the same three | the management commands their Kusto endpoint answers | [`MONITOR_COMMANDS_PAGE`] |
//! | Resource Graph | the whole list of tabular operators and join kinds | [`RESOURCE_GRAPH_PAGE`] |
//! | any | articles whose `monikers` leave a service out ([`Support::NotListed`]) | [`KQL_REFERENCE`] |
//!
//! Defender XDR publishes no list of exceptions, so nothing is said about it.
//! `set` is left out on purpose: its article does not name Azure Monitor, but
//! log queries document `set` options of their own.

/// A service that speaks KQL.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "camelCase")]
pub enum KqlDialect {
    /// Azure Data Explorer, the free cluster and the emulator.
    #[default]
    DataExplorer,
    /// A Microsoft Fabric eventhouse or KQL database.
    FabricEventhouse,
    LogAnalytics,
    ApplicationInsights,
    Sentinel,
    DefenderXdr,
    ResourceGraph,
}

impl KqlDialect {
    pub const ALL: [Self; 7] = [
        Self::DataExplorer,
        Self::FabricEventhouse,
        Self::LogAnalytics,
        Self::ApplicationInsights,
        Self::Sentinel,
        Self::DefenderXdr,
        Self::ResourceGraph,
    ];

    /// The dialect a host serves. Sentinel shares Log Analytics' endpoint,
    /// so it is only ever chosen by the user.
    pub fn from_host(host: &str) -> Self {
        let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
        let on = |suffix: &str| {
            host.strip_suffix(suffix)
                .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
        };
        if on("kusto.fabric.microsoft.com") || on("kusto.data.microsoft.com") {
            Self::FabricEventhouse
        } else if on("ade.loganalytics.io")
            || on("api.loganalytics.io")
            || on("api.loganalytics.azure.com")
            || on("adx.monitor.azure.com")
        {
            Self::LogAnalytics
        } else if on("ade.applicationinsights.io") || on("api.applicationinsights.io") {
            Self::ApplicationInsights
        } else {
            Self::DataExplorer
        }
    }
}

pub const AZURE_MONITOR_PAGE: &str = "https://learn.microsoft.com/en-us/azure/azure-monitor/logs/log-query-overview#language-differences";
pub const MONITOR_COMMANDS_PAGE: &str = "https://learn.microsoft.com/en-us/azure/data-explorer/query-monitor-data#function-supportability";
pub const RESOURCE_GRAPH_PAGE: &str = "https://learn.microsoft.com/en-us/azure/governance/resource-graph/concepts/query-language#supported-kql-language-elements";
pub const KQL_REFERENCE: &str = "https://learn.microsoft.com/en-us/kusto/query/";

/// What kind of word is asked about; the same word can be two of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Construct {
    /// A tabular operator after a pipe.
    Operator,
    Function,
    /// The first word of a statement (`alias`, `declare`, `pattern`).
    Statement,
    /// The name after `evaluate`.
    Plugin,
    /// The value of a join's `kind=`.
    JoinKind,
    /// The name after `render`.
    Visualization,
}

/// What the documentation says about a construct on a service.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Support {
    /// Supported, or nothing is known against it. A word this table has never
    /// heard of is always this.
    Accepted,
    /// The construct's article does not name the service. It may still work,
    /// so this ranks and annotates but is never a finding.
    NotListed { source: &'static str },
    /// A page about the service says it is not supported.
    Unsupported { source: &'static str },
}

/// Not supported in Azure Monitor, by name ([`AZURE_MONITOR_PAGE`]).
const MONITOR_UNSUPPORTED: &[(Construct, &[&str])] = &[
    (Construct::Statement, &["alias", "declare"]),
    (
        Construct::Function,
        &[
            "cluster",
            "database",
            "cursor_after",
            "cursor_before_or_at",
            "cursor_current",
            "current_cursor",
            "current_principal",
            "extent_id",
            "extent_tags",
        ],
    ),
    (Construct::Plugin, &["python", "sql_request"]),
];

/// Articles that name Azure Data Explorer and Fabric but not Azure Monitor.
const MONITOR_NOT_LISTED: &[(Construct, &[&str])] = &[
    (Construct::Operator, &["fork"]),
    (Construct::Statement, &["pattern", "restrict"]),
    (Construct::Function, &["current_principal_is_member_of"]),
    (
        Construct::Plugin,
        &[
            "ai_chat_completion",
            "ai_chat_completion_prompt",
            "ai_embeddings",
            "cosmosdb_sql_request",
            "http_request",
            "http_request_post",
            "mysql_request",
            "postgresql_request",
            "r",
        ],
    ),
    (
        Construct::Visualization,
        &["ladderchart", "pivotchart", "timepivot", "treemap"],
    ),
];

/// Articles that name Azure Data Explorer alone.
const FABRIC_NOT_LISTED: &[(Construct, &[&str])] = &[
    (Construct::Plugin, &["r"]),
    (
        Construct::Visualization,
        &["ladderchart", "pivotchart", "timepivot", "treemap"],
    ),
];

/// "Operators exclusive to Azure Monitor" ([`AZURE_MONITOR_PAGE`]).
const MONITOR_ONLY_FUNCTIONS: &[&str] = &["workspace", "app", "resource"];

/// Every tabular operator Resource Graph supports ([`RESOURCE_GRAPH_PAGE`]).
const RESOURCE_GRAPH_OPERATORS: &[&str] = &[
    "count",
    "distinct",
    "extend",
    "join",
    "limit",
    "mvexpand",
    "mv-expand",
    "order",
    "parse",
    "project",
    "project-away",
    "sort",
    "summarize",
    "take",
    "top",
    "union",
    "where",
];

/// The join kinds Resource Graph supports ([`RESOURCE_GRAPH_PAGE`]).
const RESOURCE_GRAPH_JOIN_KINDS: &[&str] = &["innerunique", "inner", "leftouter", "fullouter"];

fn holds(table: &[(Construct, &[&str])], construct: Construct, name: &str) -> bool {
    table
        .iter()
        .any(|(c, names)| *c == construct && names.contains(&name))
}

impl KqlDialect {
    /// The service's name, which is not translated.
    pub fn label(self) -> &'static str {
        match self {
            Self::DataExplorer => "Azure Data Explorer",
            Self::FabricEventhouse => "Fabric Eventhouse",
            Self::LogAnalytics => "Log Analytics",
            Self::ApplicationInsights => "Application Insights",
            Self::Sentinel => "Microsoft Sentinel",
            Self::DefenderXdr => "Defender XDR",
            Self::ResourceGraph => "Azure Resource Graph",
        }
    }

    /// Whether the service is Azure Monitor under one of its names.
    pub fn is_azure_monitor(self) -> bool {
        matches!(
            self,
            Self::LogAnalytics | Self::ApplicationInsights | Self::Sentinel
        )
    }

    /// What the documentation says about `name` on this service. `name` is
    /// lower case for operators, kinds and statements, as written for
    /// functions. A word that is not in the table is accepted.
    pub fn support(self, construct: Construct, name: &str) -> Support {
        if self.is_azure_monitor() {
            if holds(MONITOR_UNSUPPORTED, construct, name) {
                return Support::Unsupported {
                    source: AZURE_MONITOR_PAGE,
                };
            }
            if holds(MONITOR_NOT_LISTED, construct, name) {
                return Support::NotListed {
                    source: KQL_REFERENCE,
                };
            }
            return Support::Accepted;
        }
        match self {
            Self::DataExplorer | Self::FabricEventhouse
                if construct == Construct::Function && MONITOR_ONLY_FUNCTIONS.contains(&name) =>
            {
                Support::Unsupported {
                    source: AZURE_MONITOR_PAGE,
                }
            }
            Self::FabricEventhouse if holds(FABRIC_NOT_LISTED, construct, name) => {
                Support::NotListed {
                    source: KQL_REFERENCE,
                }
            }
            Self::ResourceGraph
                if (construct == Construct::Operator
                    && !RESOURCE_GRAPH_OPERATORS.contains(&name))
                    || (construct == Construct::JoinKind
                        && !RESOURCE_GRAPH_JOIN_KINDS.contains(&name)) =>
            {
                Support::Unsupported {
                    source: RESOURCE_GRAPH_PAGE,
                }
            }
            _ => Support::Accepted,
        }
    }

    /// Whether the service's Kusto endpoint answers a management command
    /// (`command` starts at its `.`). Azure Monitor's answers three
    /// ([`MONITOR_COMMANDS_PAGE`]); nothing is said about the others.
    pub fn command_support(self, command: &str) -> Support {
        if !self.is_azure_monitor() {
            return Support::Accepted;
        }
        let words: Vec<String> = command
            .trim_start_matches('.')
            .split_whitespace()
            .map(str::to_ascii_lowercase)
            .collect();
        let word = |i: usize| words.get(i).map(String::as_str);
        let answered = word(0) == Some("show")
            && (matches!(word(1), Some("functions" | "function"))
                || (word(1) == Some("database") && words.iter().any(|w| w == "schema")));
        if answered {
            Support::Accepted
        } else {
            Support::Unsupported {
                source: MONITOR_COMMANDS_PAGE,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lookalike_host_is_not_the_service() {
        assert_eq!(
            KqlDialect::from_host("ade.loganalytics.io"),
            KqlDialect::LogAnalytics
        );
        assert_eq!(
            KqlDialect::from_host("evilade.loganalytics.io"),
            KqlDialect::DataExplorer
        );
        assert_eq!(
            KqlDialect::from_host("x.z0.kusto.fabric.microsoft.com"),
            KqlDialect::FabricEventhouse
        );
    }

    #[test]
    fn support_follows_the_documentation_and_unknown_words_are_accepted() {
        use Construct::*;
        let unsupported = |d: KqlDialect, c: Construct, n: &str| {
            matches!(d.support(c, n), Support::Unsupported { .. })
        };
        for monitor in [
            KqlDialect::LogAnalytics,
            KqlDialect::ApplicationInsights,
            KqlDialect::Sentinel,
        ] {
            assert!(unsupported(monitor, Function, "cluster"));
            assert!(unsupported(monitor, Statement, "alias"));
            assert!(unsupported(monitor, Plugin, "python"));
            assert_eq!(monitor.support(Function, "workspace"), Support::Accepted);
            assert!(matches!(
                monitor.support(Operator, "fork"),
                Support::NotListed { .. }
            ));
        }
        assert!(unsupported(KqlDialect::DataExplorer, Function, "workspace"));
        assert!(unsupported(KqlDialect::ResourceGraph, Operator, "mv-apply"));
        assert!(unsupported(KqlDialect::ResourceGraph, JoinKind, "leftanti"));
        assert_eq!(
            KqlDialect::ResourceGraph.support(Operator, "summarize"),
            Support::Accepted
        );
        for dialect in KqlDialect::ALL {
            for construct in [Function, Statement, Plugin, Visualization] {
                assert_eq!(
                    dialect.support(construct, "some_future_word"),
                    Support::Accepted,
                    "{dialect:?} {construct:?}"
                );
            }
            // Defender publishes no exceptions, so none are claimed.
            assert_eq!(
                KqlDialect::DefenderXdr.support(Operator, "fork"),
                Support::Accepted
            );
        }
    }

    #[test]
    fn azure_monitor_answers_three_commands() {
        let monitor = KqlDialect::LogAnalytics;
        for ok in [
            ".show functions",
            ".show function F",
            ".SHOW database ['my-app'] schema as json",
        ] {
            assert_eq!(monitor.command_support(ok), Support::Accepted, "{ok}");
        }
        for no in [".show tables", ".drop table T", ".show database D"] {
            assert_ne!(monitor.command_support(no), Support::Accepted, "{no}");
            assert_eq!(
                KqlDialect::DataExplorer.command_support(no),
                Support::Accepted
            );
        }
    }
}
