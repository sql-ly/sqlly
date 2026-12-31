//! Classic Application Insights names, rewritten to the workspace ones
//! (`requests` to `AppRequests`, `timestamp` to `TimeGenerated`).
//!
//! The maps are the ones in
//! learn.microsoft.com/previous-versions/azure/azure-monitor/app/convert-classic-resource.
//! The rewrite works on tokens, so strings and comments never change. It
//! leaves alone what it cannot be sure of and says so in [`Note`]s.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_lang::kql::lexer::{Token, TokenKind, lex};

/// Classic table, workspace table, and the columns only it renames.
struct Table {
    classic: &'static str,
    workspace: &'static str,
    /// Classic and workspace column; an empty second name was removed.
    columns: &'static [(&'static str, &'static str)],
}

const RESULT: &[(&str, &str)] = &[
    ("duration", "DurationMs"),
    ("location", "Location"),
    ("message", "Message"),
    ("performanceBucket", "PerformanceBucket"),
    ("size", "Size"),
    ("success", "Success"),
];

const TABLES: &[Table] = &[
    Table {
        classic: "availabilityResults",
        workspace: "AppAvailabilityResults",
        columns: RESULT,
    },
    Table {
        classic: "browserTimings",
        workspace: "AppBrowserTimings",
        columns: &[
            ("networkDuration", "NetworkDurationMs"),
            ("performanceBucket", "PerformanceBucket"),
            ("processingDuration", "ProcessingDurationMs"),
            ("receiveDuration", "ReceiveDurationMs"),
            ("sendDuration", "SendDurationMs"),
            ("totalDuration", "TotalDurationMs"),
            ("url", "Url"),
        ],
    },
    Table {
        classic: "dependencies",
        workspace: "AppDependencies",
        columns: &[
            ("data", "Data"),
            ("duration", "DurationMs"),
            ("performanceBucket", "PerformanceBucket"),
            ("resultCode", "ResultCode"),
            ("success", "Success"),
            ("target", "Target"),
            ("type", "DependencyType"),
        ],
    },
    Table {
        classic: "customEvents",
        workspace: "AppEvents",
        columns: &[],
    },
    Table {
        classic: "customMetrics",
        workspace: "AppMetrics",
        columns: &[
            ("value", ""),
            ("valueCount", "ItemCount"),
            ("valueMax", "Max"),
            ("valueMin", "Min"),
            ("valueStdDev", ""),
            ("valueSum", "Sum"),
        ],
    },
    Table {
        classic: "pageViews",
        workspace: "AppPageViews",
        columns: &[
            ("duration", "DurationMs"),
            ("performanceBucket", "PerformanceBucket"),
            ("url", "Url"),
        ],
    },
    Table {
        classic: "performanceCounters",
        workspace: "AppPerformanceCounters",
        columns: &[
            ("category", "Category"),
            ("counter", ""),
            ("instance", "Instance"),
            ("value", "Value"),
        ],
    },
    Table {
        classic: "requests",
        workspace: "AppRequests",
        columns: &[
            ("duration", "DurationMs"),
            ("performanceBucket", "PerformanceBucket"),
            ("resultCode", "ResultCode"),
            ("source", "Source"),
            ("success", "Success"),
            ("url", "Url"),
        ],
    },
    Table {
        classic: "exceptions",
        workspace: "AppExceptions",
        columns: &[
            ("assembly", "Assembly"),
            ("details", "Details"),
            ("handledAt", "HandledAt"),
            ("innermostAssembly", "InnermostAssembly"),
            ("innermostMessage", "InnermostMessage"),
            ("innermostMethod", "InnermostMethod"),
            ("innermostType", "InnermostType"),
            ("message", "Message"),
            ("method", "Method"),
            ("outerAssembly", "OuterAssembly"),
            ("outerMessage", "OuterMessage"),
            ("outerMethod", "OuterMethod"),
            ("outerType", "OuterType"),
            ("problemId", "ProblemId"),
            ("severityLevel", "SeverityLevel"),
            ("type", "ExceptionType"),
        ],
    },
    Table {
        classic: "traces",
        workspace: "AppTraces",
        columns: &[("message", "Message"), ("severityLevel", "SeverityLevel")],
    },
];

const COMMON: &[(&str, &str)] = &[
    ("appId", "ResourceGUID"),
    ("application_Version", "AppVersion"),
    ("appName", ""),
    ("client_Browser", "ClientBrowser"),
    ("client_City", "ClientCity"),
    ("client_CountryOrRegion", "ClientCountryOrRegion"),
    ("client_IP", "ClientIP"),
    ("client_Model", "ClientModel"),
    ("client_OS", "ClientOS"),
    ("client_StateOrProvince", "ClientStateOrProvince"),
    ("client_Type", "ClientType"),
    ("cloud_RoleInstance", "AppRoleInstance"),
    ("cloud_RoleName", "AppRoleName"),
    ("customDimensions", "Properties"),
    ("customMeasurements", "Measurements"),
    ("id", "Id"),
    ("iKey", "IKey"),
    ("itemCount", "ItemCount"),
    ("itemId", ""),
    ("itemType", "Type"),
    ("name", "Name"),
    ("operation_Id", "OperationId"),
    ("operation_Name", "OperationName"),
    ("operation_ParentId", "ParentId"),
    ("operation_SyntheticSource", "SyntheticSource"),
    ("sdkVersion", "SDKVersion"),
    ("session_Id", "SessionId"),
    ("timestamp", "TimeGenerated"),
    ("user_AccountId", "UserAccountId"),
    ("user_AuthenticatedId", "UserAuthenticatedId"),
    ("user_Id", "UserId"),
];

/// Something the user should look at.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Note {
    /// The workspace tables have no such column. The name was left in place.
    Removed(String),
    /// The query's tables rename this column differently. Left in place.
    Ambiguous(String),
    /// The query gives this name a meaning of its own from some point on,
    /// so later uses were left in place.
    OwnName(String),
    /// `success` held text and `Success` holds true or false.
    SuccessType,
    /// The query reads another app through `app()`, where the classic names
    /// stay valid. Nothing was changed.
    OtherApp,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rewrite {
    pub text: String,
    /// Every name that changed, classic first.
    pub changes: Vec<(String, String)>,
    pub notes: Vec<Note>,
}

/// One nesting level: the statement, or the inside of a parenthesis.
#[derive(Default)]
struct Level {
    /// The operator of the current stage.
    operator: String,
    /// No token of this level was read yet.
    at_start: bool,
    /// The parenthesis belongs to a call that takes values, so a lone name
    /// in it is a column.
    arguments: bool,
    after_on: bool,
}

/// Rewrite `query`. Without a classic table in it nothing changes: a
/// workspace query may use `timestamp` or `name` for something else.
pub fn to_workspace(query: &str) -> Rewrite {
    let tokens: Vec<Token> = lex(query)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    let unchanged = |notes| Rewrite {
        text: query.to_string(),
        changes: Vec::new(),
        notes,
    };
    let tables = table_tokens(query, &tokens);
    let calls: BTreeSet<&str> = tokens
        .windows(2)
        .filter(|pair| pair[0].kind == TokenKind::Ident && pair[1].kind == TokenKind::LParen)
        .map(|pair| pair[0].text(query))
        .collect();
    if calls.contains("app") {
        return unchanged(vec![Note::OtherApp]);
    }
    if tables.is_empty() {
        return unchanged(Vec::new());
    }

    // What each column becomes, given the tables this query reads.
    let used: BTreeSet<&str> = tables.values().map(|t| t.classic).collect();
    let mut columns: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (classic, workspace) in COMMON.iter().chain(
        TABLES
            .iter()
            .filter(|t| used.contains(t.classic))
            .flat_map(|t| t.columns),
    ) {
        columns.entry(classic).or_default().insert(workspace);
    }

    let mut notes = BTreeSet::new();
    let mut changes: Vec<(String, String)> = Vec::new();
    let mut edits: Vec<(usize, usize, String)> = Vec::new();
    // Names the query defined: in the current stage, and in earlier ones.
    // A stage's own definitions are visible only after it.
    let mut defining: BTreeSet<String> = BTreeSet::new();
    let mut defined: BTreeSet<String> = BTreeSet::new();
    for (i, token) in tokens.iter().enumerate() {
        if matches!(token.kind, TokenKind::Pipe | TokenKind::Semicolon) {
            defined.append(&mut defining);
        }
        if token.kind != TokenKind::Ident {
            continue;
        }
        let name = token.text(query);
        let new = if let Some(table) = tables.get(&i) {
            table.workspace.to_string()
        } else {
            let next = tokens.get(i + 1);
            if next.is_some_and(|t| t.kind == TokenKind::LParen) || is_member(query, &tokens, i) {
                continue;
            }
            if next.is_some_and(|t| t.text(query) == "=") {
                defining.insert(name.to_string());
                continue;
            }
            let Some((column, prefix, suffix)) = column_in(name, &columns, &calls) else {
                continue;
            };
            if defined.contains(name) {
                notes.insert(Note::OwnName(name.to_string()));
                continue;
            }
            let targets = &columns[column];
            let mut found = targets.iter();
            let target = match (found.next(), found.next()) {
                (Some(&""), None) => {
                    notes.insert(Note::Removed(column.to_string()));
                    continue;
                }
                (Some(target), None) => *target,
                _ => {
                    notes.insert(Note::Ambiguous(column.to_string()));
                    continue;
                }
            };
            if column == "success" {
                notes.insert(Note::SuccessType);
            }
            format!("{prefix}{target}{suffix}")
        };
        let change = (name.to_string(), new.clone());
        if !changes.contains(&change) {
            changes.push(change);
        }
        edits.push((token.start, token.end, new));
    }

    let mut text = String::with_capacity(query.len());
    let mut at = 0;
    for (start, end, new) in edits {
        text.push_str(&query[at..start]);
        text.push_str(&new);
        at = end;
    }
    text.push_str(&query[at..]);
    Rewrite {
        text,
        changes,
        notes: notes.into_iter().collect(),
    }
}

/// Whether the name follows a dot, as in `customDimensions.name`. The sides
/// of a join (`$left.name`) are columns all the same.
fn is_member(query: &str, tokens: &[Token], i: usize) -> bool {
    i >= 1
        && tokens[i - 1].kind == TokenKind::Dot
        && !(i >= 2 && matches!(tokens[i - 2].text(query), "$left" | "$right"))
}

/// The classic column `name` stands for. `summarize avg(duration)` names its
/// result `avg_duration`, which changes with the column.
fn column_in<'a>(
    name: &'a str,
    columns: &BTreeMap<&str, BTreeSet<&str>>,
    calls: &BTreeSet<&str>,
) -> Option<(&'a str, &'a str, &'a str)> {
    if columns.contains_key(name) {
        return Some((name, "", ""));
    }
    let at = name.find('_')?;
    let function = &name[..at];
    if !calls.contains(function) && !(function == "percentile" && calls.contains("percentiles")) {
        return None;
    }
    let (prefix, rest) = name.split_at(at + 1);
    if columns.contains_key(rest) {
        return Some((rest, prefix, ""));
    }
    // `percentile_duration_95`
    let end = rest.trim_end_matches(|c: char| c.is_ascii_digit() || c == '_');
    let (column, suffix) = rest.split_at(end.len());
    (function == "percentile" && columns.contains_key(column)).then_some((column, prefix, suffix))
}

/// The tokens that name a classic table, by their position.
fn table_tokens(query: &str, tokens: &[Token]) -> BTreeMap<usize, &'static Table> {
    let fresh = |arguments| Level {
        at_start: true,
        arguments,
        ..Level::default()
    };
    let mut levels = vec![fresh(false)];
    let mut own: BTreeSet<&str> = BTreeSet::new();
    let mut found = BTreeMap::new();
    for (i, token) in tokens.iter().enumerate() {
        let text = token.text(query);
        let next = tokens.get(i + 1);
        let Some(level) = levels.last_mut() else {
            break;
        };
        match token.kind {
            TokenKind::LParen => {
                let before = (i > 0).then(|| &tokens[i - 1]);
                let word = before
                    .filter(|t| t.kind == TokenKind::Ident)
                    .map(|t| t.text(query));
                let sources = matches!(level.operator.as_str(), "union" | "find" | "search")
                    && word == Some("in");
                // `join kind=inner (requests)`: the word is a value, no call.
                let combines = matches!(level.operator.as_str(), "union" | "join" | "lookup");
                let value = combines && i >= 2 && tokens[i - 2].text(query) == "=";
                let arguments = !sources
                    && !value
                    && word.is_some_and(|word| {
                        !matches!(
                            word,
                            "materialize" | "toscalar" | "union" | "join" | "lookup"
                        )
                    });
                level.at_start = false;
                let mut inside = fresh(arguments);
                if sources {
                    inside.operator = "union".to_string();
                }
                levels.push(inside);
                continue;
            }
            TokenKind::RParen => {
                if levels.len() > 1 {
                    levels.pop();
                }
                continue;
            }
            TokenKind::Pipe => {
                level.operator.clear();
                level.after_on = false;
                level.at_start = false;
                if let Some(next) = next {
                    level.operator = next.text(query).to_string();
                }
                continue;
            }
            TokenKind::Semicolon => {
                *level = fresh(false);
                continue;
            }
            TokenKind::Ident => {}
            _ => {
                // `let x = requests`: what follows starts a pipeline.
                level.at_start = text == "=" && level.operator == "let";
                continue;
            }
        }
        let at_start = std::mem::take(&mut level.at_start);
        if at_start && matches!(text, "let" | "union" | "find" | "search") {
            level.operator = text.to_string();
            continue;
        }
        if text == "on" {
            level.after_on = true;
        }
        let follows = |wanted: &str| next.is_some_and(|t| t.text(query) == wanted);
        if follows("=") {
            // `let requests = …` hides the table from here on.
            if level.operator == "let" {
                own.insert(text);
            }
            continue;
        }
        let place = if at_start || level.operator == "let" {
            at_start && (!level.arguments || follows("|"))
        } else {
            matches!(level.operator.as_str(), "union" | "join" | "lookup") && !level.after_on
        };
        let member = i > 0 && tokens[i - 1].kind == TokenKind::Dot;
        if !place || member || follows("(") || follows(".") || own.contains(text) {
            continue;
        }
        if let Some(table) = TABLES.iter().find(|t| t.classic == text) {
            found.insert(i, table);
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewrite(query: &str) -> String {
        to_workspace(query).text
    }

    #[test]
    fn tables_and_columns_change() {
        assert_eq!(
            rewrite(
                "requests\n| where timestamp > ago(1d) and success == false\n| summarize count(), avg(duration) by operation_Name, bin(timestamp, 1h)"
            ),
            "AppRequests\n| where TimeGenerated > ago(1d) and Success == false\n| summarize count(), avg(DurationMs) by OperationName, bin(TimeGenerated, 1h)"
        );
    }

    #[test]
    fn tables_are_found_where_a_query_reads_them() {
        for (classic, workspace) in [
            (
                "union requests, traces | count",
                "union AppRequests, AppTraces | count",
            ),
            (
                "union kind=outer (requests | take 1), traces",
                "union kind=outer (AppRequests | take 1), AppTraces",
            ),
            (
                "let r = requests | take 5; r | join kind=inner (exceptions) on operation_Id",
                "let r = AppRequests | take 5; r | join kind=inner (AppExceptions) on OperationId",
            ),
            (
                "requests | join traces on $left.operation_Id == $right.operation_Id",
                "AppRequests | join AppTraces on $left.OperationId == $right.OperationId",
            ),
            (
                "traces | where operation_Id in (requests | project operation_Id)",
                "AppTraces | where OperationId in (AppRequests | project OperationId)",
            ),
            (
                "find in (requests, traces) where message has 'x'",
                "find in (AppRequests, AppTraces) where Message has 'x'",
            ),
            (
                "let n = toscalar(requests | count); print n",
                "let n = toscalar(AppRequests | count); print n",
            ),
        ] {
            assert_eq!(rewrite(classic), workspace);
        }
    }

    /// The main promise: what is not a classic name stays as it was written.
    #[test]
    fn everything_else_stays() {
        for query in [
            "",
            "AppRequests | where Name == 'requests'",
            "MyTable | project timestamp, name, duration",
            "MyTable | summarize requests = count() by name | order by requests",
            "let requests = datatable(timestamp:datetime)[]; requests | where timestamp > ago(1d)",
        ] {
            let same = to_workspace(query);
            assert_eq!(same.text, query);
            assert!(same.changes.is_empty(), "{query}");
        }
        assert_eq!(
            rewrite(
                "requests // requests by timestamp\n| where url has 'timestamp' and customDimensions.name == \"id\""
            ),
            "AppRequests // requests by timestamp\n| where Url has 'timestamp' and Properties.name == \"id\""
        );
    }

    #[test]
    fn a_name_the_query_defines_is_its_own() {
        let result = to_workspace(
            "requests | extend duration = duration / 1000 | where duration > 5 | project name",
        );
        assert_eq!(
            result.text,
            "AppRequests | extend duration = DurationMs / 1000 | where duration > 5 | project Name"
        );
        assert_eq!(result.notes, [Note::OwnName("duration".into())]);
    }

    #[test]
    fn automatic_result_names_follow_their_column() {
        assert_eq!(
            rewrite(
                "requests | summarize avg(duration), sum(itemCount) | order by avg_duration, sum_itemCount"
            ),
            "AppRequests | summarize avg(DurationMs), sum(ItemCount) | order by avg_DurationMs, sum_ItemCount"
        );
        assert_eq!(
            rewrite(
                "requests | summarize percentiles(duration, 50, 95) | project percentile_duration_95"
            ),
            "AppRequests | summarize percentiles(DurationMs, 50, 95) | project percentile_DurationMs_95"
        );
    }

    #[test]
    fn doubts_are_reported() {
        let removed = to_workspace("customMetrics | summarize sum(value) by appName");
        assert_eq!(removed.text, "AppMetrics | summarize sum(value) by appName");
        assert_eq!(
            removed.notes,
            [
                Note::Removed("appName".into()),
                Note::Removed("value".into())
            ]
        );
        let both = to_workspace("union dependencies, exceptions | project type");
        assert!(both.text.ends_with("project type"));
        assert_eq!(both.notes, [Note::Ambiguous("type".into())]);
        assert_eq!(
            to_workspace("requests | where success == 'True'").notes,
            [Note::SuccessType]
        );
        let other = "union requests, app('x').requests | project timestamp";
        let other_app = to_workspace(other);
        assert_eq!(other_app.text, other);
        assert_eq!(other_app.notes, [Note::OtherApp]);
    }

    #[test]
    fn every_table_and_column_is_listed_once() {
        for table in TABLES {
            assert_eq!(rewrite(table.classic), table.workspace);
            let names: BTreeSet<_> = table.columns.iter().map(|c| c.0).collect();
            assert_eq!(names.len(), table.columns.len(), "{}", table.classic);
        }
    }
}
