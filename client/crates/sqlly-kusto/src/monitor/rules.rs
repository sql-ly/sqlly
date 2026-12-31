//! Templates for the rules a workspace can hold. Each function checks the
//! limits Microsoft documents and returns text for the user to review and
//! deploy; SQLLY never sends one.
//!
//! Sources, all below learn.microsoft.com/azure/azure-monitor:
//! logs/logs-data-export, logs/summary-rules, logs/search-jobs,
//! alerts/alerts-create-log-alert-rule, and the REST references of
//! `scheduledQueryRules` (2021-08-01) and `summaryLogs`.

use sqlly_core::kusto_monitor::ArmScope;
use sqlly_lang::kql::lexer::{TokenKind, lex};

pub const SUMMARY_BINS: &[u32] = &[20, 30, 60, 120, 180, 360, 720, 1440];
pub const MAX_SEARCH_ROWS: u64 = 100_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RuleError {
    /// The field is empty.
    Missing(Field),
    /// The field's text is not usable as it is.
    Invalid(Field, String),
    /// A summary rule's query reads another workspace or service, or uses
    /// an operator summary rules refuse.
    NotInSummaryRule(String),
    /// A search job reads one table.
    ManyTables,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Workspace,
    ResourceGroup,
    Name,
    Query,
    Table,
    Destination,
    Start,
    End,
    Limit,
    Bin,
    Threshold,
    MeasureColumn,
    ActionGroup,
    Window,
}

/// A Bicep string. `${` would start an expression inside one.
fn bicep(value: &str) -> String {
    let mut out = String::from("'");
    let mut chars = value.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// One argument of a POSIX shell command.
fn shell(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

fn required(text: &str, field: Field) -> Result<&str, RuleError> {
    let text = text.trim();
    if text.is_empty() {
        Err(RuleError::Missing(field))
    } else {
        Ok(text)
    }
}

fn checked(text: &str, field: Field, allowed: impl Fn(char) -> bool) -> Result<&str, RuleError> {
    let text = required(text, field)?;
    // A leading dash would be read as an option of the command.
    if text.starts_with('-') || !text.chars().all(allowed) {
        return Err(RuleError::Invalid(field, text.to_string()));
    }
    Ok(text)
}

fn plain(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')
}

fn group(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '(' | ')')
}

fn table_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn resource(text: &str, field: Field, kinds: &[&str]) -> Result<String, RuleError> {
    let text = required(text, field)?;
    ArmScope::parse(text)
        .ok()
        .and_then(|scope| scope.resource)
        .filter(|(kind, _)| kinds.is_empty() || kinds.iter().any(|k| k.eq_ignore_ascii_case(kind)))
        .map(|_| text.to_string())
        .ok_or_else(|| RuleError::Invalid(field, text.to_string()))
}

#[derive(Debug, Clone, Default)]
pub struct DataExport {
    pub resource_group: String,
    pub workspace: String,
    pub name: String,
    pub tables: Vec<String>,
    /// The resource ID of a storage account or Event Hubs namespace.
    pub destination: String,
    /// Empty for one event hub per table.
    pub event_hub: String,
}

/// An Azure CLI script that creates a data export rule.
pub fn data_export(rule: &DataExport) -> Result<String, RuleError> {
    const STORAGE: &str = "Microsoft.Storage/storageAccounts";
    const HUBS: &str = "Microsoft.EventHub/namespaces";
    let group = checked(&rule.resource_group, Field::ResourceGroup, group)?;
    let workspace = checked(&rule.workspace, Field::Workspace, plain)?;
    let name = checked(&rule.name, Field::Name, plain)?;
    if rule.tables.is_empty() {
        return Err(RuleError::Missing(Field::Table));
    }
    let tables = rule
        .tables
        .iter()
        .map(|table| checked(table, Field::Table, table_char).map(shell))
        .collect::<Result<Vec<_>, _>>()?
        .join(" ");
    let destination = resource(&rule.destination, Field::Destination, &[STORAGE, HUBS])?;
    let mut out = format!(
        "az monitor log-analytics workspace data-export create \\\n  --resource-group {} \\\n  --workspace-name {} \\\n  --name {} \\\n  --tables {tables} \\\n  --destination {}",
        shell(group),
        shell(workspace),
        shell(name),
        shell(&destination)
    );
    let hub = rule.event_hub.trim();
    if !hub.is_empty() {
        if resource(&destination, Field::Destination, &[HUBS]).is_err() {
            return Err(RuleError::Invalid(Field::Destination, destination));
        }
        out.push_str(&format!(
            " \\\n  --event-hub-name {}",
            shell(checked(hub, Field::Destination, plain)?)
        ));
    }
    out.push('\n');
    Ok(out)
}

#[derive(Debug, Clone, Default)]
pub struct SummaryRule {
    pub workspace: String,
    pub name: String,
    pub description: String,
    pub query: String,
    pub bin_minutes: u32,
    pub destination: String,
}

/// A Bicep template for a summary rule.
pub fn summary_rule(rule: &SummaryRule) -> Result<String, RuleError> {
    let workspace = checked(&rule.workspace, Field::Workspace, plain)?;
    let name = checked(&rule.name, Field::Name, plain)?;
    let query = required(&rule.query, Field::Query)?;
    if let Some(word) = refused_in_summary(query) {
        return Err(RuleError::NotInSummaryRule(word));
    }
    if !SUMMARY_BINS.contains(&rule.bin_minutes) {
        return Err(RuleError::Invalid(Field::Bin, rule.bin_minutes.to_string()));
    }
    let destination = checked(&rule.destination, Field::Destination, table_char)?;
    if !destination.ends_with("_CL") {
        return Err(RuleError::Invalid(
            Field::Destination,
            destination.to_string(),
        ));
    }
    Ok(format!(
        "resource workspace 'Microsoft.OperationalInsights/workspaces@2026-03-01' existing = {{\n  name: {}\n}}\n\nresource rule 'Microsoft.OperationalInsights/workspaces/summaryLogs@2026-03-01' = {{\n  parent: workspace\n  name: {}\n  properties: {{\n    ruleType: 'User'\n    description: {}\n    ruleDefinition: {{\n      query: {}\n      binSize: {}\n      destinationTable: {}\n    }}\n  }}\n}}\n",
        bicep(workspace),
        bicep(name),
        bicep(rule.description.trim()),
        bicep(query),
        rule.bin_minutes,
        bicep(destination)
    ))
}

/// The first word of `query` a summary rule refuses.
fn refused_in_summary(query: &str) -> Option<String> {
    let tokens: Vec<_> = lex(query)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    tokens.iter().enumerate().find_map(|(i, token)| {
        if token.kind != TokenKind::Ident {
            return None;
        }
        let word = token.text(query);
        let next = tokens.get(i + 1);
        let called = next.is_some_and(|t| t.kind == TokenKind::LParen);
        let refused = match word {
            "workspace" | "app" | "resource" | "adx" | "arg" | "bag_unpack" | "narrow"
            | "pivot" => called,
            "union" => next.is_some_and(|t| t.text(query).starts_with('*')),
            _ => false,
        };
        refused.then(|| word.to_string())
    })
}

#[derive(Debug, Clone, Default)]
pub struct SearchJob {
    pub resource_group: String,
    pub workspace: String,
    /// The table the results go to, ending in `_SRCH`.
    pub table: String,
    pub query: String,
    pub start: String,
    pub end: String,
    pub limit: u64,
}

/// An Azure CLI script that starts a search job.
pub fn search_job(job: &SearchJob) -> Result<String, RuleError> {
    let group = checked(&job.resource_group, Field::ResourceGroup, group)?;
    let workspace = checked(&job.workspace, Field::Workspace, plain)?;
    let table = checked(&job.table, Field::Name, table_char)?;
    if !table.ends_with("_SRCH") {
        return Err(RuleError::Invalid(Field::Name, table.to_string()));
    }
    let query = required(&job.query, Field::Query)?;
    let joins = lex(query).iter().any(|t| {
        t.kind == TokenKind::Ident && matches!(t.text(query), "union" | "join" | "lookup")
    });
    if joins {
        return Err(RuleError::ManyTables);
    }
    let start = instant(&job.start, Field::Start)?;
    let end = instant(&job.end, Field::End)?;
    if start >= end {
        return Err(RuleError::Invalid(Field::End, job.end.trim().to_string()));
    }
    if job.limit == 0 || job.limit > MAX_SEARCH_ROWS {
        return Err(RuleError::Invalid(Field::Limit, job.limit.to_string()));
    }
    let time = |t: chrono::DateTime<chrono::Utc>| t.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    Ok(format!(
        "az monitor log-analytics workspace table search-job create \\\n  --resource-group {} \\\n  --workspace-name {} \\\n  --name {} \\\n  --search-query {} \\\n  --limit {} \\\n  --start-search-time {} \\\n  --end-search-time {} \\\n  --no-wait\n",
        shell(group),
        shell(workspace),
        shell(table),
        shell(query),
        job.limit,
        shell(&time(start)),
        shell(&time(end))
    ))
}

/// A UTC time such as `2026-01-31T10:00:00Z`, or a date.
fn instant(text: &str, field: Field) -> Result<chrono::DateTime<chrono::Utc>, RuleError> {
    let text = required(text, field)?;
    let whole = if text.contains('T') {
        text.to_string()
    } else {
        format!("{text}T00:00:00Z")
    };
    chrono::DateTime::parse_from_rfc3339(&whole)
        .map(|t| t.with_timezone(&chrono::Utc))
        .map_err(|_| RuleError::Invalid(field, text.to_string()))
}

/// What an alert compares with its threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Measure {
    /// How many rows the query returned.
    Rows,
    /// A number the query calculated.
    Column {
        name: String,
        aggregation: Aggregation,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregation {
    Average,
    Minimum,
    Maximum,
    Total,
}

impl Aggregation {
    fn id(self) -> &'static str {
        match self {
            Self::Average => "Average",
            Self::Minimum => "Minimum",
            Self::Maximum => "Maximum",
            Self::Total => "Total",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Alert {
    /// The resource ID the query runs on: a workspace, app or resource.
    pub scope: String,
    pub name: String,
    pub query: String,
    pub measure: Measure,
    pub threshold: String,
    /// Evaluation period and frequency in minutes.
    pub window_minutes: u32,
    /// Empty when no one should be told.
    pub action_group: String,
}

/// Whether the query already adds rows up. Counting the rows of such a
/// query counts groups, not events, and is almost never what is meant.
pub fn summarizes(query: &str) -> bool {
    let mut stage_starts = true;
    for token in lex(query).iter().filter(|t| !t.kind.is_trivia()) {
        if stage_starts && matches!(token.text(query), "summarize" | "make-series" | "count") {
            return true;
        }
        stage_starts = token.kind == TokenKind::Pipe;
    }
    false
}

/// A Bicep template for a scheduled query alert rule. It is created
/// switched off, so deploying it to look at it wakes nobody.
pub fn alert(rule: &Alert) -> Result<String, RuleError> {
    let scope = resource(&rule.scope, Field::Workspace, &[])?;
    let name = required(&rule.name, Field::Name)?;
    if name.contains(|c: char| c.is_control() || "*#&+:<>?@%{}\\/".contains(c)) {
        return Err(RuleError::Invalid(Field::Name, name.to_string()));
    }
    let query = required(&rule.query, Field::Query)?;
    let threshold = required(&rule.threshold, Field::Threshold)?;
    // Bicep has whole numbers only; a fraction goes through `json()`.
    let threshold = match (threshold.parse::<i64>(), threshold.parse::<f64>()) {
        (Ok(whole), _) => whole.to_string(),
        (_, Ok(number)) if number.is_finite() => format!("json('{number}')"),
        _ => return Err(RuleError::Invalid(Field::Threshold, threshold.to_string())),
    };
    let window = match rule.window_minutes {
        minutes @ (5 | 10 | 15 | 30 | 45) => format!("PT{minutes}M"),
        minutes if (60..=1440).contains(&minutes) && minutes.is_multiple_of(60) => {
            format!("PT{}H", minutes / 60)
        }
        other => return Err(RuleError::Invalid(Field::Window, other.to_string())),
    };
    let measure = match &rule.measure {
        Measure::Rows => "          timeAggregation: 'Count'\n".to_string(),
        Measure::Column { name, aggregation } => format!(
            "          timeAggregation: '{}'\n          metricMeasureColumn: {}\n",
            aggregation.id(),
            bicep(required(name, Field::MeasureColumn)?)
        ),
    };
    let actions = if rule.action_group.trim().is_empty() {
        String::new()
    } else {
        let group = resource(
            &rule.action_group,
            Field::ActionGroup,
            &["microsoft.insights/actionGroups"],
        )?;
        format!(
            "    actions: {{\n      actionGroups: [\n        {}\n      ]\n    }}\n",
            bicep(&group)
        )
    };
    Ok(format!(
        "param location string = resourceGroup().location\n\nresource alert 'Microsoft.Insights/scheduledQueryRules@2021-08-01' = {{\n  name: {name}\n  location: location\n  kind: 'LogAlert'\n  properties: {{\n    displayName: {name}\n    severity: 3\n    enabled: false\n    evaluationFrequency: '{window}'\n    windowSize: '{window}'\n    scopes: [\n      {scope}\n    ]\n    criteria: {{\n      allOf: [\n        {{\n          query: {query}\n{measure}          operator: 'GreaterThan'\n          threshold: {threshold}\n          failingPeriods: {{\n            numberOfEvaluationPeriods: 1\n            minFailingPeriodsToAlert: 1\n          }}\n        }}\n      ]\n    }}\n    autoMitigate: true\n{actions}  }}\n}}\n",
        name = bicep(name),
        scope = bicep(&scope),
        query = bicep(query),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str =
        "/subscriptions/11111111-2222-3333-4444-555555555555/resourceGroups/rg/providers";

    fn alert_on(query: &str, measure: Measure, threshold: &str) -> Result<String, RuleError> {
        alert(&Alert {
            scope: format!("{ROOT}/Microsoft.OperationalInsights/workspaces/w"),
            name: "it's slow".into(),
            query: query.into(),
            measure,
            threshold: threshold.into(),
            window_minutes: 60,
            action_group: String::new(),
        })
    }

    #[test]
    fn text_cannot_leave_its_quotes() {
        assert_eq!(bicep("a'b\\${x}\n$5"), r"'a\'b\\\${x}\n$5'");
        assert_eq!(shell("a'; rm -rf / #"), r"'a'\''; rm -rf / #'");
    }

    #[test]
    fn an_alert_counts_rows_or_measures_a_column() {
        let rows = alert_on("T | where Name == 'x'", Measure::Rows, "0").unwrap();
        assert!(rows.contains("timeAggregation: 'Count'"));
        assert!(!rows.contains("metricMeasureColumn"));
        assert!(rows.contains(r"query: 'T | where Name == \'x\''"));
        assert!(rows.contains(r"name: 'it\'s slow'"));
        assert!(rows.contains("windowSize: 'PT1H'"));
        assert!(rows.contains("enabled: false"));
        let column = Measure::Column {
            name: "AvgMs".into(),
            aggregation: Aggregation::Average,
        };
        let measured = alert_on("T | summarize AvgMs = avg(X)", column, "1.5").unwrap();
        assert!(measured.contains("metricMeasureColumn: 'AvgMs'"));
        assert!(measured.contains("threshold: json('1.5')"));
        for bad in ["", "NaN", "inf", "1; x"] {
            assert!(alert_on("T", Measure::Rows, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_summary_is_noticed() {
        assert!(summarizes("T | where a == 1 | summarize count() by b"));
        assert!(summarizes("T\n| count"));
        assert!(!summarizes("T | where Name == 'summarize' // | summarize"));
        assert!(!summarizes("T | extend count = 1"));
    }

    #[test]
    fn summary_rules_keep_their_limits() {
        let good = SummaryRule {
            workspace: "w".into(),
            name: "r".into(),
            description: String::new(),
            query: "T | summarize count() by A".into(),
            bin_minutes: 60,
            destination: "Out_CL".into(),
        };
        assert!(summary_rule(&good).unwrap().contains("binSize: 60"));
        let with = |change: &dyn Fn(&mut SummaryRule)| {
            let mut rule = good.clone();
            change(&mut rule);
            summary_rule(&rule).unwrap_err()
        };
        assert!(matches!(
            with(&|r| r.bin_minutes = 45),
            RuleError::Invalid(Field::Bin, _)
        ));
        assert!(matches!(
            with(&|r| r.destination = "Out".into()),
            RuleError::Invalid(Field::Destination, _)
        ));
        for query in [
            "workspace('x').T",
            "union *",
            "T | evaluate pivot(A)",
            "adx('c/d').T",
        ] {
            assert!(
                matches!(
                    with(&|r| r.query = query.into()),
                    RuleError::NotInSummaryRule(_)
                ),
                "{query}"
            );
        }
    }

    #[test]
    fn search_jobs_keep_their_limits() {
        let good = SearchJob {
            resource_group: "rg".into(),
            workspace: "w".into(),
            table: "Found_SRCH".into(),
            query: "Syslog | where M has 'it'".into(),
            start: "2026-01-01".into(),
            end: "2026-01-02T00:00:00Z".into(),
            limit: 1000,
        };
        let script = search_job(&good).unwrap();
        assert!(script.contains(r"--search-query 'Syslog | where M has '\''it'\'''"));
        assert!(script.contains("--start-search-time '2026-01-01T00:00:00Z'"));
        let with = |change: &dyn Fn(&mut SearchJob)| {
            let mut job = good.clone();
            change(&mut job);
            search_job(&job).unwrap_err()
        };
        assert_eq!(
            with(&|j| j.query = "A | union B".into()),
            RuleError::ManyTables
        );
        assert!(matches!(
            with(&|j| j.table = "Found".into()),
            RuleError::Invalid(Field::Name, _)
        ));
        assert!(matches!(
            with(&|j| j.limit = MAX_SEARCH_ROWS + 1),
            RuleError::Invalid(Field::Limit, _)
        ));
        assert!(matches!(
            with(&|j| j.end = "2025-01-01".into()),
            RuleError::Invalid(Field::End, _)
        ));
        assert!(matches!(
            with(&|j| j.workspace = "--debug".into()),
            RuleError::Invalid(Field::Workspace, _)
        ));
    }

    #[test]
    fn exports_go_to_storage_or_event_hubs() {
        let mut rule = DataExport {
            resource_group: "rg".into(),
            workspace: "w".into(),
            name: "r".into(),
            tables: vec!["Heartbeat".into(), "Syslog".into()],
            destination: format!("{ROOT}/Microsoft.Storage/storageAccounts/s"),
            event_hub: String::new(),
        };
        let script = data_export(&rule).unwrap();
        assert!(script.contains("--tables 'Heartbeat' 'Syslog'"));
        assert!(!script.contains("--event-hub-name"));
        rule.event_hub = "hub".into();
        assert!(data_export(&rule).is_err(), "storage has no event hub");
        rule.destination = format!("{ROOT}/Microsoft.EventHub/namespaces/n");
        assert!(
            data_export(&rule)
                .unwrap()
                .contains("--event-hub-name 'hub'")
        );
        rule.destination = format!("{ROOT}/Microsoft.Compute/virtualMachines/v");
        assert!(data_export(&rule).is_err());
    }
}
