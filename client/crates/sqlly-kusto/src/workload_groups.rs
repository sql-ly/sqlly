//! Workload groups: their limits, the function that sorts requests into
//! them, and how recent requests would sort under a new one.

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::RawTable;
use crate::policies::script::{assemble, literal, name};
use crate::policies::{Body, Change, PolicyKind, Scope, ScriptWords, Span, Verb, WayBack};
use crate::policies::{field, span_value};

pub const DEFAULT_GROUP: &str = "default";
const INTERNAL_GROUP: &str = "internal";
const VIEWS_GROUP: &str = "$materialized-views";
/// Groups a cluster can have besides the built-in ones.
pub const MAX_CUSTOM_GROUPS: usize = 16;

pub const LIST_COMMAND: &str = ".show workload_groups";
pub const CLASSIFICATION_COMMAND: &str = ".show cluster policy request_classification";

#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub name: String,
    /// `None` when the definition could not be read; such a group is shown
    /// but not edited.
    pub json: Option<Value>,
}

/// The groups of a complete `.show workload_groups` answer, or `None` when
/// it was cut short or did not carry them.
pub fn parse_groups(table: &RawTable) -> Option<Vec<Group>> {
    if table.truncated || table.rows.is_empty() {
        return None;
    }
    (0..table.rows.len())
        .map(|row| {
            Some(Group {
                name: table.text(row, &["WorkloadGroupName"])?,
                json: table.json(row, &["WorkloadGroup"]).filter(Value::is_object),
            })
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GroupKind {
    Custom,
    Default,
    /// Cannot be changed at all.
    Internal,
    /// Only its memory and fan-out limits can be changed.
    MaterializedViews,
}

pub fn group_kind(group: &str) -> GroupKind {
    match group.to_ascii_lowercase().as_str() {
        DEFAULT_GROUP => GroupKind::Default,
        INTERNAL_GROUP => GroupKind::Internal,
        VIEWS_GROUP => GroupKind::MaterializedViews,
        _ => GroupKind::Custom,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Limit {
    DataScope,
    MemoryPerQueryPerNode,
    MemoryPerIterator,
    FanoutThreads,
    FanoutNodes,
    ResultRecords,
    ResultBytes,
    ExecutionTime,
}

impl Limit {
    pub const ALL: [Self; 8] = [
        Self::ExecutionTime,
        Self::MemoryPerQueryPerNode,
        Self::MemoryPerIterator,
        Self::ResultRecords,
        Self::ResultBytes,
        Self::DataScope,
        Self::FanoutThreads,
        Self::FanoutNodes,
    ];

    /// The property's name in the policy.
    pub fn property(self) -> &'static str {
        match self {
            Self::DataScope => "DataScope",
            Self::MemoryPerQueryPerNode => "MaxMemoryPerQueryPerNode",
            Self::MemoryPerIterator => "MaxMemoryPerIterator",
            Self::FanoutThreads => "MaxFanoutThreadsPercentage",
            Self::FanoutNodes => "MaxFanoutNodesPercentage",
            Self::ResultRecords => "MaxResultRecords",
            Self::ResultBytes => "MaxResultBytes",
            Self::ExecutionTime => "MaxExecutionTime",
        }
    }

    pub fn allowed_in(self, kind: GroupKind) -> bool {
        match kind {
            GroupKind::Internal => false,
            GroupKind::MaterializedViews => matches!(
                self,
                Self::MemoryPerQueryPerNode
                    | Self::MemoryPerIterator
                    | Self::FanoutThreads
                    | Self::FanoutNodes
            ),
            GroupKind::Custom | GroupKind::Default => true,
        }
    }

    fn parse(self, text: &str) -> Option<Value> {
        let whole = |high: i64| {
            text.parse::<i64>()
                .ok()
                .filter(|n| (1..=high).contains(n))
                .map(Value::from)
        };
        match self {
            Self::DataScope => ["All", "HotCache"]
                .into_iter()
                .find(|scope| scope.eq_ignore_ascii_case(text))
                .map(Value::from),
            Self::ExecutionTime => Span::parse(text)
                .filter(|span| !span.is_zero())
                .map(|span| Value::from(span.dotnet())),
            Self::FanoutThreads | Self::FanoutNodes => whole(100),
            Self::MemoryPerIterator => whole(32_212_254_720),
            Self::MemoryPerQueryPerNode | Self::ResultRecords | Self::ResultBytes => {
                whole(i64::MAX)
            }
        }
    }
}

/// A limit as edited. Blank text means the group does not set it, and the
/// `default` group's applies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LimitEdit {
    pub text: String,
    /// The caller may ask for more with a request property.
    pub relaxable: bool,
}

pub fn limits(json: &Value) -> BTreeMap<Limit, LimitEdit> {
    let policy = field(json, "RequestLimitsPolicy");
    Limit::ALL
        .into_iter()
        .map(|limit| {
            let entry = policy.and_then(|p| field(p, limit.property()));
            let value = entry.and_then(|e| field(e, "Value"));
            let text = match value {
                None | Some(Value::Null) => String::new(),
                Some(value) if limit == Limit::ExecutionTime => {
                    span_value(value).map_or_else(|| value.to_string(), Span::kql)
                }
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
            };
            let relaxable = entry
                .and_then(|e| field(e, "IsRelaxable"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (limit, LimitEdit { text, relaxable })
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RateKind {
    Concurrent(i64),
    Requests { max: i64, window: Span },
    CpuSeconds { max: i64, window: Span },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RateLimit {
    pub enabled: bool,
    /// Counted for each principal, rather than for the group together.
    pub per_principal: bool,
    pub kind: RateKind,
}

/// A rate limit in the policy. One SQLLY does not recognise keeps its JSON
/// and is written back unchanged.
#[derive(Clone, Debug, PartialEq)]
pub enum RateEntry {
    Known(RateLimit),
    Other(Value),
}

impl RateLimit {
    pub fn is_valid(&self) -> bool {
        let window_ok =
            |window: &Span| *window >= Span::seconds(1) && *window <= Span::seconds(3600);
        match &self.kind {
            RateKind::Concurrent(max) => (0..=10_000).contains(max),
            RateKind::Requests { max, window } => {
                (1..=16_777_215).contains(max) && window_ok(window)
            }
            RateKind::CpuSeconds { max, window } => {
                (1..=828_000).contains(max) && window_ok(window)
            }
        }
    }

    fn json(&self) -> Value {
        let used = |kind: &str, max: i64, window: Span| {
            (
                "ResourceUtilization",
                json!({
                    "ResourceKind": kind,
                    "MaxUtilization": max,
                    "TimeWindow": window.dotnet(),
                }),
            )
        };
        let (kind, properties) = match self.kind {
            RateKind::Concurrent(max) => (
                "ConcurrentRequests",
                json!({ "MaxConcurrentRequests": max }),
            ),
            RateKind::Requests { max, window } => used("RequestCount", max, window),
            RateKind::CpuSeconds { max, window } => used("TotalCpuSeconds", max, window),
        };
        json!({
            "IsEnabled": self.enabled,
            "Scope": if self.per_principal { "Principal" } else { "WorkloadGroup" },
            "LimitKind": kind,
            "Properties": properties,
        })
    }

    fn parse(json: &Value) -> Option<Self> {
        let properties = field(json, "Properties")?;
        let whole = |name| field(properties, name)?.as_i64();
        let kind = match field(json, "LimitKind")?.as_str()? {
            "ConcurrentRequests" => RateKind::Concurrent(whole("MaxConcurrentRequests")?),
            "ResourceUtilization" => {
                let max = whole("MaxUtilization")?;
                let window = span_value(field(properties, "TimeWindow")?)?;
                match field(properties, "ResourceKind")?.as_str()? {
                    "RequestCount" => RateKind::Requests { max, window },
                    "TotalCpuSeconds" => RateKind::CpuSeconds { max, window },
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some(Self {
            enabled: field(json, "IsEnabled")?.as_bool()?,
            per_principal: match field(json, "Scope")?.as_str()? {
                "Principal" => true,
                "WorkloadGroup" => false,
                _ => return None,
            },
            kind,
        })
    }
}

pub fn rate_limits(json: &Value) -> Vec<RateEntry> {
    field(json, "RequestRateLimitPolicies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| {
            RateLimit::parse(item).map_or_else(|| RateEntry::Other(item.clone()), RateEntry::Known)
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GroupProblem {
    BadName,
    /// A group of this name exists; a new one would replace it.
    NameTaken,
    TooManyGroups,
    /// The built-in group takes no such change.
    NotEditable,
    /// The current definition could not be read.
    CurrentUnknown,
    BadLimit(Limit),
    LimitNotAllowed(Limit),
    /// The default group must set every limit.
    DefaultNeedsLimit(Limit),
    /// The default group must limit concurrent requests.
    DefaultNeedsConcurrent,
    BadRateLimit,
    NothingChanged,
}

/// A group as edited.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GroupEdit {
    pub name: String,
    pub limits: BTreeMap<Limit, LimitEdit>,
    pub rates: Vec<RateEntry>,
}

/// A command over a group and the one that undoes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroupChange {
    pub command: String,
    way_back: WayBack,
    /// Sends the whole definition, instead of the changed limits.
    pub replaces: bool,
}

impl GroupChange {
    pub fn script(&self, words: &ScriptWords) -> String {
        assemble(&self.command, &self.way_back, words)
    }
}

fn create_or_alter(group: &str, json: &Value) -> String {
    format!(
        ".create-or-alter workload_group {} {}",
        name(group),
        literal(&json.to_string())
    )
}

fn drop_command(group: &str) -> String {
    format!(".drop workload_group {}", name(group))
}

/// Set `key` in `object`, keeping the spelling a present one has.
fn put(object: &mut Map<String, Value>, key: &str, value: Option<Value>) {
    let present = object.keys().find(|k| k.eq_ignore_ascii_case(key)).cloned();
    match value {
        Some(value) => {
            object.insert(present.unwrap_or_else(|| key.to_string()), value);
        }
        None => {
            if let Some(key) = present {
                object.remove(&key);
            }
        }
    }
}

/// The command for `edit`. `current` is the group being edited, `None` for a
/// new one; `groups` is every group on the cluster.
///
/// Changing or adding limits uses `.alter-merge`, which the documentation
/// says keeps the others. Anything else, a cleared limit included, sends the
/// whole definition as it was read plus the edit.
pub fn change_group(
    edit: &GroupEdit,
    current: Option<&Group>,
    groups: &[Group],
) -> Result<GroupChange, Vec<GroupProblem>> {
    let mut problems = Vec::new();
    let group = edit.name.trim();
    let kind = group_kind(group);
    if kind == GroupKind::Internal {
        return Err(vec![GroupProblem::NotEditable]);
    }
    let base = match current {
        Some(current) => match &current.json {
            Some(json) => json.clone(),
            None => return Err(vec![GroupProblem::CurrentUnknown]),
        },
        None => {
            if group.is_empty() || group.chars().any(char::is_control) {
                problems.push(GroupProblem::BadName);
            }
            if groups.iter().any(|g| g.name.eq_ignore_ascii_case(group)) {
                problems.push(GroupProblem::NameTaken);
            }
            let custom = |g: &&Group| group_kind(&g.name) == GroupKind::Custom;
            if groups.iter().filter(custom).count() >= MAX_CUSTOM_GROUPS {
                problems.push(GroupProblem::TooManyGroups);
            }
            json!({})
        }
    };

    let before = limits(&base);
    let mut changed = Map::new();
    let mut cleared = Vec::new();
    for (limit, now) in &edit.limits {
        let text = now.text.trim();
        if text.is_empty() && kind == GroupKind::Default {
            problems.push(GroupProblem::DefaultNeedsLimit(*limit));
            continue;
        }
        let same = before.get(limit).is_some_and(|was| {
            was.text == text && (text.is_empty() || was.relaxable == now.relaxable)
        });
        if same {
            continue;
        }
        if !limit.allowed_in(kind) {
            problems.push(GroupProblem::LimitNotAllowed(*limit));
        } else if text.is_empty() {
            cleared.push(*limit);
        } else if let Some(value) = limit.parse(text) {
            changed.insert(
                limit.property().to_string(),
                json!({ "IsRelaxable": now.relaxable, "Value": value }),
            );
        } else {
            problems.push(GroupProblem::BadLimit(*limit));
        }
    }

    let rates_changed = edit.rates != rate_limits(&base);
    if rates_changed && kind == GroupKind::MaterializedViews {
        problems.push(GroupProblem::NotEditable);
    }
    let known = |entry: &RateEntry| match entry {
        RateEntry::Known(rate) => Some(rate.clone()),
        RateEntry::Other(_) => None,
    };
    if rates_changed && edit.rates.iter().filter_map(known).any(|r| !r.is_valid()) {
        problems.push(GroupProblem::BadRateLimit);
    }
    let concurrent = |rate: RateLimit| {
        rate.enabled && !rate.per_principal && matches!(rate.kind, RateKind::Concurrent(_))
    };
    if rates_changed
        && kind == GroupKind::Default
        && !edit.rates.iter().filter_map(known).any(concurrent)
    {
        problems.push(GroupProblem::DefaultNeedsConcurrent);
    }
    if !problems.is_empty() {
        return Err(problems);
    }
    if current.is_some() && changed.is_empty() && cleared.is_empty() && !rates_changed {
        return Err(vec![GroupProblem::NothingChanged]);
    }

    let way_back = match current {
        Some(current) => create_or_alter(&current.name, &base),
        None => drop_command(group),
    };
    if current.is_some() && cleared.is_empty() && !rates_changed {
        return Ok(GroupChange {
            command: format!(
                ".alter-merge workload_group {} {}",
                name(group),
                literal(&json!({ "RequestLimitsPolicy": changed }).to_string())
            ),
            way_back: WayBack::Command(way_back),
            replaces: false,
        });
    }

    let mut whole = base.as_object().cloned().unwrap_or_default();
    let mut policy = field(&base, "RequestLimitsPolicy")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for limit in cleared {
        put(&mut policy, limit.property(), None);
    }
    for (property, value) in changed {
        put(&mut policy, &property, Some(value));
    }
    if !policy.is_empty() || field(&base, "RequestLimitsPolicy").is_some() {
        put(
            &mut whole,
            "RequestLimitsPolicy",
            Some(Value::Object(policy)),
        );
    }
    if rates_changed {
        let rates = edit.rates.iter().map(|entry| match entry {
            RateEntry::Known(rate) => rate.json(),
            RateEntry::Other(json) => json.clone(),
        });
        put(
            &mut whole,
            "RequestRateLimitPolicies",
            Some(rates.collect()),
        );
    }
    Ok(GroupChange {
        command: create_or_alter(group, &Value::Object(whole)),
        way_back: WayBack::Command(way_back),
        replaces: true,
    })
}

pub fn drop_group(group: &Group) -> Result<GroupChange, GroupProblem> {
    if group_kind(&group.name) != GroupKind::Custom {
        return Err(GroupProblem::NotEditable);
    }
    let json = group.json.as_ref().ok_or(GroupProblem::CurrentUnknown)?;
    Ok(GroupChange {
        command: drop_command(&group.name),
        way_back: WayBack::Command(create_or_alter(&group.name, json)),
        replaces: true,
    })
}

/// What a classification rule looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Property {
    Application,
    Database,
    Principal,
    RequestType,
    /// Membership of an Entra group.
    MemberOf,
    Consistency,
    Description,
    Text,
}

impl Property {
    pub const ALL: [Self; 8] = [
        Self::Application,
        Self::Database,
        Self::Principal,
        Self::RequestType,
        Self::MemberOf,
        Self::Consistency,
        Self::Description,
        Self::Text,
    ];

    fn key(self) -> Option<&'static str> {
        Some(match self {
            Self::Application => "current_application",
            Self::Database => "current_database",
            Self::Principal => "current_principal",
            Self::RequestType => "request_type",
            Self::Consistency => "query_consistency",
            Self::Description => "request_description",
            Self::Text => "request_text",
            Self::MemberOf => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Test {
    Equals,
    Has,
    StartsWith,
}

impl Test {
    pub const ALL: [Self; 3] = [Self::Equals, Self::Has, Self::StartsWith];
}

/// Requests matching this go to `group`. Rules are tried in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub property: Property,
    pub test: Test,
    pub value: String,
    /// Narrow it to queries, or to commands.
    pub request_type: Option<RequestType>,
    pub group: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestType {
    Query,
    Command,
}

/// The function body for `rules`; everything else goes to `default`.
pub fn rules_function(rules: &[Rule]) -> String {
    let fallback = literal(DEFAULT_GROUP);
    if rules.is_empty() {
        return fallback;
    }
    let mut out = String::from("case(");
    for rule in rules {
        let value = literal(rule.value.trim());
        let mut test = match rule.property.key() {
            None => format!("current_principal_is_member_of({value})"),
            Some(key) => match rule.test {
                Test::Equals => format!("request_properties.{key} == {value}"),
                Test::Has => format!("request_properties.{key} has {value}"),
                Test::StartsWith => {
                    format!("tostring(request_properties.{key}) startswith {value}")
                }
            },
        };
        if let Some(kind) = rule.request_type {
            let kind = match kind {
                RequestType::Query => "Query",
                RequestType::Command => "Command",
            };
            test.push_str(&format!(" and request_properties.request_type == '{kind}'"));
        }
        out.push_str(&format!("{test}, {},\n     ", literal(rule.group.trim())));
    }
    out + &fallback + ")"
}

/// `function` with string contents and comments blanked.
fn code_only(function: &str) -> String {
    let mut out = String::new();
    let mut chars = function.chars().peekable();
    let mut verbatim = false;
    while let Some(c) = chars.next() {
        match c {
            '/' if chars.peek() == Some(&'/') => {
                let _ = chars.by_ref().find(|c| *c == '\n');
                out.push('\n');
            }
            '\'' | '"' => {
                while let Some(next) = chars.next() {
                    if next == '\\' && !verbatim {
                        chars.next();
                    } else if next == c {
                        break;
                    }
                }
                out.push_str("''");
            }
            _ => out.push(c),
        }
        verbatim = c == '@';
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FunctionProblem {
    Empty,
    /// Classification functions may not name other entities.
    Forbidden(&'static str),
}

pub fn check_function(function: &str) -> Result<(), FunctionProblem> {
    let code = code_only(function).to_ascii_lowercase();
    if code.trim().is_empty() {
        return Err(FunctionProblem::Empty);
    }
    let words: Vec<&str> = code
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .collect();
    if words.contains(&"externaldata") {
        return Err(FunctionProblem::Forbidden("externaldata"));
    }
    let calls = |word: &str| {
        code.match_indices(word).any(|(at, _)| {
            let before = code[..at].chars().next_back();
            !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                && code[at + word.len()..].trim_start().starts_with('(')
        })
    };
    for word in ["external_table", "cluster", "database", "table"] {
        if calls(word) {
            return Err(FunctionProblem::Forbidden(word));
        }
    }
    Ok(())
}

/// The change that installs `function`.
pub fn classification_change(function: &str, enabled: bool) -> Result<Change, FunctionProblem> {
    check_function(function)?;
    Ok(Change {
        kind: PolicyKind::RequestClassification,
        scope: Scope::Cluster,
        verb: Verb::Alter,
        body: Body::Classification {
            enabled,
            function: function.trim().to_string(),
        },
    })
}

/// Where the preview can differ from what the cluster would really do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gap {
    /// Membership is checked for the person running the preview.
    Membership,
    /// The history does not carry this property, so it is empty here.
    Consistency,
    Description,
    /// The history's text may be masked differently.
    Text,
    /// The time of the preview, not of the request.
    Clock,
}

pub fn gaps(function: &str) -> Vec<Gap> {
    let code = code_only(function);
    // A property can also be read as `request_properties['name']`, which
    // `code_only` blanks, so the names are looked for in the full text.
    [
        (Gap::Membership, code.contains("is_member_of")),
        (Gap::Consistency, function.contains("query_consistency")),
        (Gap::Description, function.contains("request_description")),
        (Gap::Text, function.contains("request_text")),
        (Gap::Clock, code.contains("now(") || code.contains("ago(")),
    ]
    .into_iter()
    .filter_map(|(gap, found)| found.then_some(gap))
    .collect()
}

/// Requests a preview looks at, newest first.
pub const PREVIEW_REQUESTS: u32 = 20_000;

/// The read that sorts recent requests with `function`, without the cluster's
/// own work, which no function sorts. `None` for a body
/// that is not one expression, which cannot be tried outside the policy.
pub fn preview_query(function: &str, hours: u32) -> Option<String> {
    check_function(function).ok()?;
    let code = code_only(function);
    let mut depth = 0i32;
    for c in code.chars() {
        depth += match c {
            '(' | '[' | '{' => 1,
            ')' | ']' | '}' => -1,
            ';' | '|' => return None,
            _ => 0,
        };
        if depth < 0 {
            return None;
        }
    }
    if depth != 0 || code.trim_start().starts_with("let ") {
        return None;
    }
    Some(format!(
        ".show commands-and-queries\n\
         | where StartedOn > ago({hours}h)\n\
         | where WorkloadGroup !in~ ('{INTERNAL_GROUP}', '{VIEWS_GROUP}')\n\
         | top {PREVIEW_REQUESTS} by StartedOn desc\n\
         | extend request_properties = bag_pack('current_database', Database, 'current_application', Application, 'current_principal', Principal, 'query_consistency', '', 'request_description', '', 'request_text', substring(Text, 0, 65536), 'request_type', iff(CommandType == 'Query', 'Query', 'Command'))\n\
         | extend ProposedGroup = tostring(\n{}\n)\n\
         | summarize Requests = count(), CpuSeconds = sum(TotalCpu) / 1s by CurrentGroup = WorkloadGroup, ProposedGroup",
        function.trim()
    ))
}

/// Requests that move between two groups, or stay.
#[derive(Clone, Debug, PartialEq)]
pub struct Move {
    pub from: String,
    /// Where the request would land.
    pub to: String,
    /// The name the function returned, when no group has it.
    pub unknown_group: Option<String>,
    pub requests: i64,
    pub cpu_seconds: Option<f64>,
}

impl Move {
    pub fn stays(&self) -> bool {
        self.from.eq_ignore_ascii_case(&self.to)
    }
}

/// The answer to [`preview_query`], most requests first. `None` when a
/// needed column is missing.
pub fn moves(table: &RawTable, groups: &[Group]) -> Option<Vec<Move>> {
    table.column(&["ProposedGroup"])?;
    table.column(&["CurrentGroup"])?;
    let mut out = (0..table.rows.len())
        .map(|row| {
            let proposed = table.text(row, &["ProposedGroup"]);
            let known = proposed
                .as_ref()
                .and_then(|p| groups.iter().find(|g| g.name.eq_ignore_ascii_case(p)));
            Some(Move {
                from: table.text(row, &["CurrentGroup"]).unwrap_or_default(),
                to: known.map_or_else(|| DEFAULT_GROUP.to_string(), |g| g.name.clone()),
                unknown_group: proposed.filter(|_| known.is_none()),
                requests: table.integer(row, &["Requests"])?,
                cpu_seconds: table.number(row, &["CpuSeconds"]),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    out.sort_by_key(|m| std::cmp::Reverse(m.requests));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policies::script::tests::live;

    fn group(name: &str, json: Value) -> Group {
        Group {
            name: name.into(),
            json: Some(json),
        }
    }

    fn reports() -> Group {
        group(
            "Reports",
            json!({
                "RequestLimitsPolicy": {
                    "MaxResultRecords": { "IsRelaxable": true, "Value": 1000 },
                    "MaxExecutionTime": { "IsRelaxable": false, "Value": "00:04:00" }
                },
                "RequestRateLimitPolicies": [{ "LimitKind": "Future" }],
                "SomethingNew": { "A": 1 }
            }),
        )
    }

    fn edit_of(group: &Group) -> GroupEdit {
        let json = group.json.as_ref().expect("json");
        GroupEdit {
            name: group.name.clone(),
            limits: limits(json),
            rates: rate_limits(json),
        }
    }

    fn set(edit: &mut GroupEdit, limit: Limit, text: &str) {
        edit.limits.entry(limit).or_default().text = text.into();
    }

    #[test]
    fn a_changed_limit_is_merged_and_a_cleared_one_sends_everything_else_back() {
        let current = reports();
        let groups = [current.clone()];
        let mut edit = edit_of(&current);
        assert_eq!(
            change_group(&edit, Some(&current), &groups),
            Err(vec![GroupProblem::NothingChanged])
        );
        set(&mut edit, Limit::ExecutionTime, "2m");
        let change = change_group(&edit, Some(&current), &groups).expect("change");
        assert!(!change.replaces);
        assert_eq!(
            change.command,
            ".alter-merge workload_group ['Reports'] '{\"RequestLimitsPolicy\":{\"MaxExecutionTime\":{\"IsRelaxable\":false,\"Value\":\"00:02:00\"}}}'"
        );
        set(&mut edit, Limit::ResultRecords, "");
        let change = change_group(&edit, Some(&current), &groups).expect("change");
        assert!(change.replaces);
        assert!(!change.command.contains("MaxResultRecords"));
        for kept in ["SomethingNew", "Future", "00:02:00"] {
            assert!(change.command.contains(kept), "{kept}");
        }
        let script = change.script(&ScriptWords::default());
        assert_eq!(live(&script), [change.command]);
        assert!(script.contains("// .create-or-alter workload_group ['Reports'] '{"));
        assert!(script.contains("MaxResultRecords"));
    }

    #[test]
    fn a_group_nobody_could_read_is_not_replaced() {
        let unread = Group {
            name: "Reports".into(),
            json: None,
        };
        let edit = GroupEdit {
            name: "Reports".into(),
            ..Default::default()
        };
        assert_eq!(
            change_group(&edit, Some(&unread), &[]),
            Err(vec![GroupProblem::CurrentUnknown])
        );
        assert_eq!(drop_group(&unread), Err(GroupProblem::CurrentUnknown));
        assert_eq!(
            change_group(&edit, None, &[reports()]),
            Err(vec![GroupProblem::NameTaken])
        );
        let mut cut = RawTable::from_text(
            &["WorkloadGroupName", "WorkloadGroup"],
            &[&["default", "{}"]],
        );
        assert_eq!(parse_groups(&cut).map(|g| g.len()), Some(1));
        cut.truncated = true;
        assert_eq!(parse_groups(&cut), None);
    }

    #[test]
    fn built_in_groups_keep_their_rules() {
        let default = group(
            "default",
            json!({ "RequestLimitsPolicy": { "MaxResultRecords": { "Value": 5 } } }),
        );
        let mut edit = edit_of(&default);
        set(&mut edit, Limit::ResultRecords, "");
        let problems = change_group(&edit, Some(&default), &[]).expect_err("refused");
        assert!(problems.contains(&GroupProblem::DefaultNeedsLimit(Limit::ResultRecords)));
        assert_eq!(drop_group(&default), Err(GroupProblem::NotEditable));

        let views = group("$materialized-views", json!({}));
        let mut edit = edit_of(&views);
        set(&mut edit, Limit::ResultRecords, "10");
        assert_eq!(
            change_group(&edit, Some(&views), &[]),
            Err(vec![GroupProblem::LimitNotAllowed(Limit::ResultRecords)])
        );
    }

    #[test]
    fn rate_limits_survive_a_round_trip_and_keep_their_bounds() {
        for kind in [
            RateKind::Concurrent(100),
            RateKind::Requests {
                max: 50,
                window: Span::seconds(60),
            },
            RateKind::CpuSeconds {
                max: 8000,
                window: Span::seconds(3600),
            },
        ] {
            let rate = RateLimit {
                enabled: true,
                per_principal: true,
                kind,
            };
            assert!(rate.is_valid());
            assert_eq!(RateLimit::parse(&rate.json()), Some(rate));
        }
        let too_long = RateLimit {
            enabled: true,
            per_principal: false,
            kind: RateKind::Requests {
                max: 1,
                window: Span::seconds(3601),
            },
        };
        assert!(!too_long.is_valid());
    }

    #[test]
    fn rules_become_one_expression_with_quoted_values() {
        assert_eq!(rules_function(&[]), "'default'");
        let rule = Rule {
            property: Property::Application,
            test: Test::Equals,
            value: "it's\nme".into(),
            request_type: Some(RequestType::Query),
            group: "Ad'hoc".into(),
        };
        assert_eq!(
            rules_function(&[rule]),
            "case(request_properties.current_application == 'it\\'s\\nme' and request_properties.request_type == 'Query', 'Ad\\'hoc',\n     'default')"
        );
    }

    #[test]
    fn forbidden_references_are_found_in_code_but_not_in_text() {
        for (function, word) in [
            ("iff(cluster('x').a == 1, 'a', 'b')", "cluster"),
            ("tostring(toscalar(external_table ('T')))", "external_table"),
            ("externaldata(a:string)['x']", "externaldata"),
        ] {
            assert_eq!(
                check_function(function),
                Err(FunctionProblem::Forbidden(word))
            );
        }
        for fine in [
            "iff(request_properties.current_database == 'table(x)', 'a', 'b')",
            "'a' // database('x')",
            "iff(my_table(1), 'a', 'b')",
        ] {
            assert_eq!(check_function(fine), Ok(()), "{fine}");
        }
        assert_eq!(check_function(" // only"), Err(FunctionProblem::Empty));
    }

    #[test]
    fn only_a_single_expression_can_be_previewed() {
        for body in [
            "let a = 1; 'x'",
            "'x') | take 1 | extend a = tostring('y'",
            "'x'; print 1",
            "iff(true, 'a', 'b'",
        ] {
            assert_eq!(preview_query(body, 24), None, "{body}");
        }
        // A trailing comment must not swallow the closing bracket.
        let query = preview_query("'a' // note", 24).expect("query");
        assert!(query.contains("'a' // note\n)"));
        assert!(query.contains("!in~ ('internal', '$materialized-views')"));
        assert!(!query.contains("\n\n"));
    }

    #[test]
    fn a_name_no_group_has_lands_in_default() {
        let table = RawTable::from_text(
            &["CurrentGroup", "ProposedGroup", "Requests", "CpuSeconds"],
            &[
                &["Reports", "Reprots", "5", "1.5"],
                &["default", "reports", "9", "2"],
            ],
        );
        let found = moves(&table, &[reports()]).expect("moves");
        assert_eq!(found[0].to, "Reports");
        assert_eq!(found[1].to, DEFAULT_GROUP);
        assert_eq!(found[1].unknown_group.as_deref(), Some("Reprots"));
        let missing = RawTable::from_text(&["CurrentGroup", "Requests"], &[]);
        assert_eq!(moves(&missing, &[]), None);
    }
}
