//! Checks a policy document against the properties, types and limits the
//! documentation gives, before it becomes a command.

use serde_json::Value;

use super::{PolicyKind, Span, field, span_value};

#[derive(Clone, Copy, Debug)]
enum Kind {
    Bool,
    /// A whole number between two bounds.
    Int(i64, i64),
    Real,
    Text,
    Span(Span, Span),
    OneOf(&'static [&'static str]),
    Any,
}

struct Prop {
    name: &'static str,
    kind: Kind,
    required: bool,
}

const fn may(name: &'static str, kind: Kind) -> Prop {
    Prop {
        name,
        kind,
        required: false,
    }
}

const fn must(name: &'static str, kind: Kind) -> Prop {
    Prop {
        name,
        kind,
        required: true,
    }
}

const COUNT: Kind = Kind::Int(0, i64::MAX);
const ANY_SPAN: Kind = Kind::Span(Span::ZERO, Span::MAX);

const CALLOUT_TYPES: &[&str] = &[
    "kusto",
    "sql",
    "mysql",
    "postgresql",
    "azure_digital_twins",
    "cosmosdb",
    "sandbox_artifacts",
    "external_data",
    "webapi",
    "azure_openai",
];

/// What is wrong with a policy document.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Problem {
    NotJson(String),
    NeedsObject,
    NeedsList,
    Missing(String),
    /// The property has the wrong type; the text names a documented example
    /// of the right one.
    WrongType {
        property: String,
        expected: String,
    },
    OutOfRange {
        property: String,
        low: String,
        high: String,
    },
    NotAllowed {
        property: String,
        allowed: String,
    },
    /// Not in the documentation. Possibly newer than SQLLY, possibly a typo
    /// the service will ignore without saying so.
    UnknownProperty(String),
    ZeroRetentionOnDatabase,
    TagPrefix(String),
    TooManyPartitionKeys,
}

impl Problem {
    /// Whether the document must be fixed before a script is written.
    pub fn blocks(&self) -> bool {
        !matches!(self, Self::UnknownProperty(_))
    }
}

fn is_list(kind: PolicyKind) -> bool {
    matches!(
        kind,
        PolicyKind::Update
            | PolicyKind::Callout
            | PolicyKind::ManagedIdentity
            | PolicyKind::ExtentTagsRetention
            | PolicyKind::Sandbox
    )
}

/// The documented properties, or `None` where SQLLY only checks the shape.
fn properties(kind: PolicyKind) -> Option<&'static [Prop]> {
    use Kind::{Any, Bool, Int, OneOf, Real, Text};
    Some(match kind {
        PolicyKind::Retention => {
            const P: &[Prop] = &[
                may("SoftDeletePeriod", ANY_SPAN),
                may("Recoverability", OneOf(&["Enabled", "Disabled"])),
            ];
            P
        }
        PolicyKind::IngestionBatching => {
            const P: &[Prop] = &[
                may(
                    "MaximumBatchingTimeSpan",
                    Kind::Span(Span::seconds(10), Span::seconds(1800)),
                ),
                may("MaximumNumberOfItems", Int(1, 25_000)),
                may("MaximumRawDataSizeMB", Int(100, 4096)),
            ];
            P
        }
        PolicyKind::StreamingIngestion => {
            const P: &[Prop] = &[must("IsEnabled", Bool), may("HintAllocatedRate", Real)];
            P
        }
        PolicyKind::Update => {
            const P: &[Prop] = &[
                may("IsEnabled", Bool),
                must("Source", Text),
                may("SourceIsWildCard", Bool),
                must("Query", Text),
                may("IsTransactional", Bool),
                may("PropagateIngestionProperties", Bool),
                may("ManagedIdentity", Any),
                may("OwnerPrincipalDetails", Any),
            ];
            P
        }
        PolicyKind::ManagedIdentity => {
            const P: &[Prop] = &[
                must("ObjectId", Text),
                must("AllowedUsages", Text),
                may("ClientId", Any),
                may("TenantId", Any),
                may("DisplayName", Any),
                may("IsSystem", Any),
            ];
            P
        }
        PolicyKind::Merge => {
            const P: &[Prop] = &[
                may("RowCountUpperBoundForMerge", COUNT),
                may("OriginalSizeMBUpperBoundForMerge", COUNT),
                may("MaxExtentsToMerge", COUNT),
                may("MaxRangeInHours", COUNT),
                may("AllowRebuild", Bool),
                may("AllowMerge", Bool),
                may("Lookback", Any),
            ];
            P
        }
        PolicyKind::Sharding => {
            const P: &[Prop] = &[
                may("ShardEngineMaxRowCount", COUNT),
                may("ShardEngineMaxExtentSizeInMb", COUNT),
                may("ShardEngineMaxOriginalSizeInMb", COUNT),
            ];
            P
        }
        PolicyKind::Partitioning => {
            const P: &[Prop] = &[
                may("PartitionKeys", Any),
                may("EffectiveDateTime", Any),
                may("MinRowCountPerOperation", COUNT),
                may("MaxRowCountPerOperation", COUNT),
                may("MaxOriginalSizePerOperation", COUNT),
            ];
            P
        }
        PolicyKind::ExtentTagsRetention => {
            const P: &[Prop] = &[must("TagPrefix", Text), must("RetentionPeriod", ANY_SPAN)];
            P
        }
        PolicyKind::Callout => {
            const P: &[Prop] = &[
                must("CalloutType", OneOf(CALLOUT_TYPES)),
                must("CalloutUriRegex", Text),
                must("CanCall", Bool),
            ];
            P
        }
        PolicyKind::Capacity => {
            const P: &[Prop] = &[
                may("IngestionCapacity", Any),
                may("ExtentsMergeCapacity", Any),
                may("ExtentsPurgeRebuildCapacity", Any),
                may("ExportCapacity", Any),
                may("ExtentsPartitionCapacity", Any),
                may("MaterializedViewsCapacity", Any),
                may("StoredQueryResultsCapacity", Any),
                may("StreamingIngestionPostProcessingCapacity", Any),
                may("PurgeStorageArtifactsCleanupCapacity", Any),
                may("PeriodicStorageArtifactsCleanupCapacity", Any),
                may("QueryAccelerationCapacity", Any),
                may("GraphSnapshotsCapacity", Any),
            ];
            P
        }
        PolicyKind::Sandbox => {
            const P: &[Prop] = &[
                must("SandboxKind", Text),
                may("IsEnabled", Bool),
                may("InitializeOnStartup", Bool),
                may("TargetCountPerNode", COUNT),
                may("MaxCpuRatePerSandbox", Int(1, 100)),
                may("MaxMemoryMbPerSandbox", COUNT),
            ];
            P
        }
        PolicyKind::QueryWeakConsistency => {
            const P: &[Prop] = &[
                may("PercentageOfNodes", Int(-1, 100)),
                may("MinimumNumberOfNodes", Int(-1, i64::MAX)),
                may("MaximumNumberOfNodes", Int(-1, i64::MAX)),
                may("SuperSlackerNumberOfNodesThreshold", Int(-1, i64::MAX)),
                may("EnableMetadataPrefetch", Bool),
                may("MaximumLagAllowedInMinutes", Int(-1, 60)),
                may("RefreshPeriodInSeconds", Int(-1, 1800)),
                may("EnableAutomaticNodesConfigurationAdjustments", Bool),
            ];
            P
        }
        _ => return None,
    })
}

fn wrong(property: &str, expected: &str) -> Problem {
    Problem::WrongType {
        property: property.to_string(),
        expected: expected.to_string(),
    }
}

fn check(prop: &Prop, value: &Value, out: &mut Vec<Problem>) {
    let property = prop.name;
    let range = |low: String, high: String| Problem::OutOfRange {
        property: property.to_string(),
        low,
        high,
    };
    match prop.kind {
        Kind::Any => {}
        Kind::Bool if !value.is_boolean() => out.push(wrong(property, "true")),
        Kind::Text if !value.as_str().is_some_and(|t| !t.trim().is_empty()) => {
            out.push(wrong(property, "\"…\""));
        }
        Kind::Real if !value.is_number() && !value.is_null() => out.push(wrong(property, "1.5")),
        Kind::Int(low, high) => match value.as_i64() {
            None => out.push(wrong(property, "100")),
            Some(n) if n < low || n > high => out.push(range(low.to_string(), high.to_string())),
            Some(_) => {}
        },
        Kind::Span(low, high) => match span_value(value) {
            None => out.push(wrong(property, "\"7.00:00:00\"")),
            Some(span) if span < low || span > high => {
                out.push(range(low.dotnet(), high.dotnet()));
            }
            Some(_) => {}
        },
        Kind::OneOf(allowed) => {
            let known = value
                .as_str()
                .is_some_and(|t| allowed.iter().any(|a| a.eq_ignore_ascii_case(t)));
            if !known {
                out.push(Problem::NotAllowed {
                    property: property.to_string(),
                    allowed: allowed.join(", "),
                });
            }
        }
        Kind::Bool | Kind::Text | Kind::Real => {}
    }
}

fn check_object(kind: PolicyKind, json: &Value, merging: bool, out: &mut Vec<Problem>) {
    let Some(object) = json.as_object() else {
        out.push(Problem::NeedsObject);
        return;
    };
    let Some(props) = properties(kind) else {
        return;
    };
    for prop in props {
        match field(json, prop.name) {
            Some(value) => check(prop, value, out),
            None if prop.required && !merging => out.push(Problem::Missing(prop.name.into())),
            None => {}
        }
    }
    for key in object.keys() {
        if !props.iter().any(|p| p.name.eq_ignore_ascii_case(key)) {
            out.push(Problem::UnknownProperty(key.clone()));
        }
    }
}

/// Everything wrong with `text` as `kind` at `level`. `merging` is an
/// `.alter-merge`, which may name only some properties of an object; list
/// entries are always complete.
pub fn validate(
    kind: PolicyKind,
    level: super::Level,
    text: &str,
    merging: bool,
) -> Result<(Value, Vec<Problem>), Problem> {
    let json: Value =
        serde_json::from_str(text).map_err(|error| Problem::NotJson(error.to_string()))?;
    let mut problems = Vec::new();
    if is_list(kind) {
        let Some(items) = json.as_array() else {
            return Err(Problem::NeedsList);
        };
        for item in items {
            check_object(kind, item, false, &mut problems);
        }
    } else {
        check_object(kind, &json, merging, &mut problems);
    }
    match kind {
        PolicyKind::Retention if level == super::Level::Database => {
            let zero = field(&json, "SoftDeletePeriod")
                .and_then(span_value)
                .is_some_and(Span::is_zero);
            if zero {
                problems.push(Problem::ZeroRetentionOnDatabase);
            }
        }
        PolicyKind::ExtentTagsRetention => {
            for prefix in json
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| field(item, "TagPrefix")?.as_str())
            {
                if !prefix.ends_with(':') || prefix.matches(':').count() != 1 {
                    problems.push(Problem::TagPrefix(prefix.to_string()));
                }
            }
        }
        PolicyKind::Partitioning => check_partition_keys(&json, &mut problems),
        _ => {}
    }
    Ok((json, problems))
}

fn check_partition_keys(json: &Value, out: &mut Vec<Problem>) {
    let Some(keys) = field(json, "PartitionKeys") else {
        return;
    };
    let Some(keys) = keys.as_array() else {
        out.push(wrong("PartitionKeys", "[…]"));
        return;
    };
    let of_kind = |kind: &str| {
        keys.iter()
            .filter(|key| {
                field(key, "Kind")
                    .and_then(Value::as_str)
                    .is_some_and(|k| k.eq_ignore_ascii_case(kind))
            })
            .count()
    };
    if keys.len() > 2 || of_kind("Hash") > 1 || of_kind("UniformRange") > 1 {
        out.push(Problem::TooManyPartitionKeys);
    }
    for key in keys {
        for name in ["ColumnName", "Kind", "Properties"] {
            if field(key, name).is_none() {
                out.push(Problem::Missing(name.to_string()));
            }
        }
        if let Some(count) = field(key, "Properties").and_then(|p| field(p, "MaxPartitionCount")) {
            check(&may("MaxPartitionCount", Kind::Int(2, 2048)), count, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Level;
    use super::*;

    fn problems(kind: PolicyKind, text: &str, merging: bool) -> Vec<Problem> {
        match validate(kind, Level::Table, text, merging) {
            Ok((_, problems)) => problems,
            Err(problem) => vec![problem],
        }
    }

    #[test]
    fn documented_examples_pass() {
        for (kind, text) in [
            (
                PolicyKind::Retention,
                r#"{"SoftDeletePeriod": "10.00:00:00", "Recoverability": "Enabled"}"#,
            ),
            (
                PolicyKind::IngestionBatching,
                r#"{"MaximumBatchingTimeSpan":"00:00:30","MaximumNumberOfItems":500,"MaximumRawDataSizeMB":1024}"#,
            ),
            (
                PolicyKind::Update,
                r#"[{"IsEnabled":true,"Source":"S","Query":"F()","IsTransactional":true,"PropagateIngestionProperties":false}]"#,
            ),
            (
                PolicyKind::Partitioning,
                r#"{"PartitionKeys":[{"ColumnName":"t","Kind":"Hash","Properties":{"Function":"XxHash64","MaxPartitionCount":128,"Seed":1}}]}"#,
            ),
            (
                PolicyKind::ExtentTagsRetention,
                r#"[{"TagPrefix":"drop-by:","RetentionPeriod":"3.00:00:00"}]"#,
            ),
            (
                PolicyKind::Callout,
                r#"[{"CalloutType":"sql","CalloutUriRegex":"x/?$","CanCall":true}]"#,
            ),
        ] {
            assert!(problems(kind, text, false).is_empty(), "{kind:?}");
        }
    }

    #[test]
    fn mistakes_are_named() {
        use Problem as P;
        assert!(matches!(
            problems(PolicyKind::Retention, "{", false)[..],
            [P::NotJson(_)]
        ));
        assert_eq!(problems(PolicyKind::Update, "{}", false), [P::NeedsList]);
        assert_eq!(problems(PolicyKind::Merge, "[]", false), [P::NeedsObject]);
        assert_eq!(
            problems(PolicyKind::Retention, r#"{"SoftDeletePeriod":"30"}"#, false),
            [wrong("SoftDeletePeriod", "\"7.00:00:00\"")]
        );
        // A typo is a warning: the service might be newer than SQLLY.
        let typo = problems(
            PolicyKind::Retention,
            r#"{"SoftDelete":"1.00:00:00"}"#,
            false,
        );
        assert_eq!(typo, [P::UnknownProperty("SoftDelete".into())]);
        assert!(!typo[0].blocks());
        assert!(matches!(
            problems(
                PolicyKind::IngestionBatching,
                r#"{"MaximumRawDataSizeMB":5}"#,
                true
            )[..],
            [P::OutOfRange { .. }]
        ));
        assert!(matches!(
            problems(
                PolicyKind::ExtentTagsRetention,
                r#"[{"TagPrefix":"a:b:","RetentionPeriod":"1.00:00:00"}]"#,
                false
            )[..],
            [P::TagPrefix(_)]
        ));
    }

    #[test]
    fn a_merge_may_leave_properties_out_but_a_list_entry_may_not() {
        assert_eq!(
            problems(PolicyKind::StreamingIngestion, "{}", false),
            [Problem::Missing("IsEnabled".into())]
        );
        assert!(problems(PolicyKind::StreamingIngestion, "{}", true).is_empty());
        assert_eq!(
            problems(
                PolicyKind::Callout,
                r#"[{"CalloutType":"sql","CanCall":true}]"#,
                true
            ),
            [Problem::Missing("CalloutUriRegex".into())]
        );
    }

    #[test]
    fn a_database_cannot_keep_nothing() {
        let zero = r#"{"SoftDeletePeriod":"00:00:00"}"#;
        let (_, on_database) =
            validate(PolicyKind::Retention, Level::Database, zero, false).expect("json");
        assert_eq!(on_database, [Problem::ZeroRetentionOnDatabase]);
        assert!(problems(PolicyKind::Retention, zero, false).is_empty());
    }
}
