//! The typed editors: which fields a policy has, what they start with, and
//! the change they add up to.

use std::collections::HashMap;

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};

use super::change::{parse_caching, parse_time, row_order, writable};
use super::{
    Body, Change, Effective, Level, PolicyKind, Problem, Reading, Scope, Span, Stored, Verb,
    effective, parse_row_order, validate,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Field {
    SoftDelete,
    Recoverable,
    HotSpan,
    /// One `from .. to` pair on each line.
    HotWindows,
    BatchTime,
    BatchItems,
    BatchMegabytes,
    StreamingOn,
    StreamingRate,
    RowSecurityOn,
    RowSecurityQuery,
    RestrictView,
    RecordIngestionTime,
    ExpiryDate,
    DropWithData,
    SortKeys,
    EncodingProfile,
    /// The whole policy as JSON.
    Json,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Control {
    Line,
    Lines,
    /// Holds `true` or `false`.
    Toggle,
    Choice(&'static [&'static str]),
}

/// The documented profiles. `Null` puts the default back.
const ENCODING_PROFILES: &[&str] = &[
    "Null",
    "Identifier",
    "BigObject",
    "BigObject32",
    "BigObjectIndexed32",
    "Vector16",
];

impl Field {
    pub fn control(self) -> Control {
        match self {
            Self::SoftDelete
            | Self::HotSpan
            | Self::BatchTime
            | Self::BatchItems
            | Self::BatchMegabytes
            | Self::StreamingRate
            | Self::ExpiryDate
            | Self::SortKeys => Control::Line,
            Self::HotWindows | Self::RowSecurityQuery | Self::Json => Control::Lines,
            Self::Recoverable
            | Self::StreamingOn
            | Self::RowSecurityOn
            | Self::RestrictView
            | Self::RecordIngestionTime
            | Self::DropWithData => Control::Toggle,
            Self::EncodingProfile => Control::Choice(ENCODING_PROFILES),
        }
    }
}

pub type Values = HashMap<Field, String>;

/// The fields of the editor for `kind` at `level`; none where it cannot be
/// changed. The classification function has its own builder.
pub fn fields(kind: PolicyKind, level: Level) -> &'static [Field] {
    use Field as F;
    if !kind.caps(level).is_some_and(|caps| caps.alter) {
        return &[];
    }
    match kind {
        PolicyKind::Retention => &[F::SoftDelete, F::Recoverable],
        PolicyKind::Caching => &[F::HotSpan, F::HotWindows],
        PolicyKind::IngestionBatching => &[F::BatchTime, F::BatchItems, F::BatchMegabytes],
        PolicyKind::StreamingIngestion => &[F::StreamingOn, F::StreamingRate],
        PolicyKind::RowLevelSecurity => &[F::RowSecurityOn, F::RowSecurityQuery],
        PolicyKind::RestrictedViewAccess => &[F::RestrictView],
        PolicyKind::IngestionTime => &[F::RecordIngestionTime],
        PolicyKind::AutoDelete => &[F::ExpiryDate, F::DropWithData],
        PolicyKind::RowOrder => &[F::SortKeys],
        PolicyKind::Encoding => &[F::EncodingProfile],
        PolicyKind::RequestClassification => &[],
        _ => &[F::Json],
    }
}

/// What the fields show first for `level`: the policy in force, wherever it
/// is set.
pub fn initial(kind: PolicyKind, level: Level, effective: Option<&Effective<'_>>) -> Values {
    let stored = match effective {
        Some(Effective::Own(stored) | Effective::Inherited(_, stored)) => Some(*stored),
        // Only this scope's own entries belong in its editor.
        Some(Effective::Combined(levels)) => levels
            .first()
            .filter(|(scope, _)| scope.level() == level)
            .map(|(_, stored)| *stored),
        _ => None,
    };
    let mut out = Values::new();
    let mut put = |field: Field, value: String| {
        out.insert(field, value);
    };
    let text = |name: &str| -> Option<String> {
        match stored?.field(name)? {
            Value::String(text) => Some(text.clone()),
            Value::Null => None,
            other => Some(other.to_string()),
        }
    };
    let on = || {
        stored
            .and_then(Stored::enabled)
            .unwrap_or(false)
            .to_string()
    };
    match kind {
        PolicyKind::Retention => {
            let period = stored.and_then(|s| s.period("SoftDeletePeriod"));
            put(
                Field::SoftDelete,
                period.unwrap_or(Span::DEFAULT_RETENTION).kql(),
            );
            let recoverable =
                !text("Recoverability").is_some_and(|t| t.eq_ignore_ascii_case("disabled"));
            put(Field::Recoverable, recoverable.to_string());
        }
        PolicyKind::Caching => {
            let caching = stored.and_then(parse_caching);
            let hot = caching.as_ref().map(|(hot, _)| hot.kql());
            put(Field::HotSpan, hot.unwrap_or_default());
            let day = |t: &DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::AutoSi, true);
            let windows: Vec<String> = caching
                .iter()
                .flat_map(|(_, windows)| windows)
                .map(|(from, to)| format!("{} .. {}", day(from), day(to)))
                .collect();
            put(Field::HotWindows, windows.join("\n"));
        }
        PolicyKind::IngestionBatching => {
            let time = stored.and_then(|s| s.period("MaximumBatchingTimeSpan"));
            put(Field::BatchTime, time.unwrap_or(Span::seconds(300)).kql());
            put(
                Field::BatchItems,
                text("MaximumNumberOfItems").unwrap_or_else(|| "500".into()),
            );
            put(
                Field::BatchMegabytes,
                text("MaximumRawDataSizeMB").unwrap_or_else(|| "1024".into()),
            );
        }
        PolicyKind::StreamingIngestion => {
            put(Field::StreamingOn, on());
            put(
                Field::StreamingRate,
                text("HintAllocatedRate").unwrap_or_default(),
            );
        }
        PolicyKind::RowLevelSecurity => {
            put(Field::RowSecurityOn, on());
            put(Field::RowSecurityQuery, text("Query").unwrap_or_default());
        }
        PolicyKind::RestrictedViewAccess => put(Field::RestrictView, on()),
        PolicyKind::IngestionTime => put(Field::RecordIngestionTime, on()),
        PolicyKind::AutoDelete => {
            put(Field::ExpiryDate, text("ExpiryDate").unwrap_or_default());
            let drop = text("DeleteIfNotEmpty").unwrap_or_else(|| "false".into());
            put(Field::DropWithData, drop);
        }
        PolicyKind::RowOrder => {
            let keys: Vec<String> = stored
                .and_then(row_order)
                .unwrap_or_default()
                .iter()
                .map(|key| {
                    let order = if key.ascending { "asc" } else { "desc" };
                    format!("{} {order}", key.column)
                })
                .collect();
            put(Field::SortKeys, keys.join(", "));
        }
        PolicyKind::Encoding => put(Field::EncodingProfile, ENCODING_PROFILES[0].to_string()),
        _ => put(
            Field::Json,
            stored
                .map(|s| match &s.json {
                    Some(json) => Stored::new(writable(kind, json).to_string()).pretty(),
                    None => s.text.clone(),
                })
                .unwrap_or_default(),
        ),
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FormProblem {
    /// Not a span with a unit, such as `30d`.
    BadSpan(Field),
    BadNumber(Field),
    BadDate(Field),
    DateInPast,
    /// This line is not `from .. to`.
    BadWindow(String),
    /// The current policy has windows SQLLY cannot read; saving would drop
    /// them.
    WindowsNotRead,
    BadSortKeys,
    EmptyQuery,
    BadChoice,
    /// Keeping nothing only works with recoverability off.
    ZeroNeedsRecoveryOff,
    Document(Problem),
}

/// The change the fields describe, with warnings that do not stop it.
/// `merge` picks `.alter-merge` for the JSON editor; the typed editors use
/// the command that touches only what they show.
pub fn build(
    kind: PolicyKind,
    scope: &Scope,
    values: &Values,
    merge: bool,
    chain: &[Reading],
    now: DateTime<Utc>,
) -> Result<(Change, Vec<Problem>), Vec<FormProblem>> {
    let raw = |field: Field| values.get(&field).map_or("", |v| v.trim());
    let on = |field: Field| raw(field) == "true";
    let span =
        |field: Field| Span::parse(raw(field)).ok_or_else(|| vec![FormProblem::BadSpan(field)]);
    let whole = |field: Field| {
        raw(field)
            .parse::<i64>()
            .map_err(|_| vec![FormProblem::BadNumber(field)])
    };
    let checked = |json: Value, verb: Verb| {
        document(kind, scope, &json.to_string(), verb == Verb::AlterMerge)
            .map(|(_, warnings)| (verb, Body::Json(json), warnings))
    };
    let (verb, body, warnings) = match kind {
        PolicyKind::Retention => {
            let (soft_delete, recoverable) = (span(Field::SoftDelete)?, on(Field::Recoverable));
            if soft_delete.is_zero() && scope.level() == Level::Database {
                return Err(vec![FormProblem::Document(
                    Problem::ZeroRetentionOnDatabase,
                )]);
            }
            if soft_delete.is_zero() && recoverable {
                return Err(vec![FormProblem::ZeroNeedsRecoveryOff]);
            }
            let body = Body::Retention {
                soft_delete,
                recoverable,
            };
            (Verb::AlterMerge, body, Vec::new())
        }
        PolicyKind::Caching => {
            let unread = match effective(kind, chain) {
                Some(Effective::Own(stored) | Effective::Inherited(_, stored)) => {
                    parse_caching(stored).is_none()
                }
                _ => false,
            };
            if unread {
                return Err(vec![FormProblem::WindowsNotRead]);
            }
            let hot = span(Field::HotSpan)?;
            let windows = raw(Field::HotWindows)
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    line.split_once("..")
                        .and_then(|(from, to)| Some((parse_time(from)?, parse_time(to)?)))
                        .filter(|(from, to)| from < to)
                        .ok_or_else(|| vec![FormProblem::BadWindow(line.trim().to_string())])
                })
                .collect::<Result<_, _>>()?;
            (Verb::Alter, Body::Caching { hot, windows }, Vec::new())
        }
        PolicyKind::IngestionBatching => checked(
            json!({
                "MaximumBatchingTimeSpan": span(Field::BatchTime)?.dotnet(),
                "MaximumNumberOfItems": whole(Field::BatchItems)?,
                "MaximumRawDataSizeMB": whole(Field::BatchMegabytes)?,
            }),
            Verb::AlterMerge,
        )?,
        PolicyKind::StreamingIngestion => {
            let rate = match raw(Field::StreamingRate) {
                "" => Value::Null,
                text => text
                    .parse::<f64>()
                    .ok()
                    .filter(|rate| rate.is_finite() && *rate >= 0.0)
                    .map(Value::from)
                    .ok_or_else(|| vec![FormProblem::BadNumber(Field::StreamingRate)])?,
            };
            checked(
                json!({ "IsEnabled": on(Field::StreamingOn), "HintAllocatedRate": rate }),
                Verb::AlterMerge,
            )?
        }
        PolicyKind::RowLevelSecurity => {
            let query = raw(Field::RowSecurityQuery);
            if query.is_empty() {
                return Err(vec![FormProblem::EmptyQuery]);
            }
            let body = Body::RowSecurity {
                enabled: on(Field::RowSecurityOn),
                query: query.to_string(),
            };
            (Verb::Alter, body, Vec::new())
        }
        PolicyKind::RestrictedViewAccess => {
            (Verb::Alter, Body::Flag(on(Field::RestrictView)), Vec::new())
        }
        PolicyKind::IngestionTime => (
            Verb::Alter,
            Body::Flag(on(Field::RecordIngestionTime)),
            Vec::new(),
        ),
        PolicyKind::AutoDelete => {
            let expiry = parse_time(raw(Field::ExpiryDate))
                .ok_or_else(|| vec![FormProblem::BadDate(Field::ExpiryDate)])?;
            if expiry <= now {
                return Err(vec![FormProblem::DateInPast]);
            }
            let body = Body::Json(json!({
                "ExpiryDate": expiry.to_rfc3339_opts(SecondsFormat::Secs, true),
                "DeleteIfNotEmpty": on(Field::DropWithData),
            }));
            (Verb::Alter, body, Vec::new())
        }
        PolicyKind::RowOrder => {
            let keys = parse_row_order(raw(Field::SortKeys))
                .ok_or_else(|| vec![FormProblem::BadSortKeys])?;
            (Verb::Alter, Body::RowOrder(keys), Vec::new())
        }
        PolicyKind::Encoding => {
            let profile = raw(Field::EncodingProfile);
            if !ENCODING_PROFILES.contains(&profile) {
                return Err(vec![FormProblem::BadChoice]);
            }
            (Verb::Alter, Body::Encoding(profile.to_string()), Vec::new())
        }
        _ => {
            let (json, warnings) = document(kind, scope, raw(Field::Json), merge)?;
            let verb = if merge { Verb::AlterMerge } else { Verb::Alter };
            (verb, Body::Json(writable(kind, &json)), warnings)
        }
    };
    Ok((
        Change {
            kind,
            scope: scope.clone(),
            verb,
            body,
        },
        warnings,
    ))
}

fn document(
    kind: PolicyKind,
    scope: &Scope,
    text: &str,
    merge: bool,
) -> Result<(Value, Vec<Problem>), Vec<FormProblem>> {
    let (json, problems) = validate(kind, scope.level(), text, merge)
        .map_err(|problem| vec![FormProblem::Document(problem)])?;
    if problems.iter().any(Problem::blocks) {
        return Err(problems
            .into_iter()
            .filter(Problem::blocks)
            .map(FormProblem::Document)
            .collect());
    }
    Ok((json, problems))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{database, set, table, unset};
    use super::*;

    fn now() -> DateTime<Utc> {
        parse_time("2026-12-27").expect("time")
    }

    fn values(pairs: &[(Field, &str)]) -> Values {
        pairs
            .iter()
            .map(|(field, value)| (*field, value.to_string()))
            .collect()
    }

    fn command(
        kind: PolicyKind,
        pairs: &[(Field, &str)],
        chain: &[Reading],
    ) -> Result<String, Vec<FormProblem>> {
        build(kind, &table(), &values(pairs), false, chain, now()).map(|(c, _)| c.command())
    }

    #[test]
    fn an_unchanged_form_writes_the_policy_it_was_shown() {
        let window = r#"{"DataHotSpan":"30.00:00:00","HotWindows":[{"MinValue":"2021-01-01T00:00:00Z","MaxValue":"2021-02-01T00:00:00Z"}]}"#;
        for (kind, stored, expected) in [
            (
                PolicyKind::Retention,
                r#"{"SoftDeletePeriod":"10.00:00:00","Recoverability":"Disabled"}"#,
                ".alter-merge table ['T'] policy retention softdelete = 10d recoverability = disabled",
            ),
            (
                PolicyKind::Caching,
                window,
                ".alter table ['T'] policy caching hot = 30d, hot_window = datetime(2021-01-01T00:00:00Z) .. datetime(2021-02-01T00:00:00Z)",
            ),
            (
                PolicyKind::RowOrder,
                "(TenantId asc, Timestamp desc)",
                ".alter table ['T'] policy roworder (['TenantId'] asc, ['Timestamp'] desc)",
            ),
            (
                PolicyKind::RestrictedViewAccess,
                "true",
                ".alter table ['T'] policy restricted_view_access true",
            ),
        ] {
            let chain = [set(table(), stored)];
            let shown = initial(kind, Level::Table, effective(kind, &chain).as_ref());
            let (change, _) =
                build(kind, &table(), &shown, false, &chain, now()).expect("a valid form");
            assert_eq!(change.command(), expected);
        }
    }

    #[test]
    fn an_inherited_value_is_what_the_form_starts_from() {
        let chain = [
            unset(table()),
            set(database(), r#"{"SoftDeletePeriod":"90.00:00:00"}"#),
        ];
        let kind = PolicyKind::Retention;
        let shown = initial(kind, Level::Table, effective(kind, &chain).as_ref());
        assert_eq!(shown[&Field::SoftDelete], "90d");
    }

    /// Where the levels add up, the cluster's entries copied into a database
    /// would stay there after the cluster drops them.
    #[test]
    fn the_clusters_identities_are_not_offered_to_a_database() {
        let kind = PolicyKind::ManagedIdentity;
        let entries = r#"[{"ObjectId":"x","AllowedUsages":"All"}]"#;
        let shown = |level: Level, chain: &[Reading]| {
            initial(kind, level, effective(kind, chain).as_ref())[&Field::Json].clone()
        };
        let cluster = set(Scope::Cluster, entries);
        assert_eq!(
            shown(Level::Database, &[unset(database()), cluster.clone()]),
            ""
        );
        assert!(shown(Level::Cluster, std::slice::from_ref(&cluster)).contains("ObjectId"));
        assert!(shown(Level::Database, &[set(database(), entries), cluster]).contains("ObjectId"));
    }

    #[test]
    fn hot_windows_that_cannot_be_read_stop_the_form() {
        let odd = r#"{"DataHotSpan":"1.00:00:00","HotWindows":[{"From":"x"}]}"#;
        assert_eq!(
            command(
                PolicyKind::Caching,
                &[(Field::HotSpan, "7d")],
                &[set(table(), odd)]
            ),
            Err(vec![FormProblem::WindowsNotRead])
        );
    }

    #[test]
    fn bad_input_is_named_not_guessed() {
        let chain = [unset(table())];
        for (kind, pairs, problem) in [
            (
                PolicyKind::Retention,
                vec![(Field::SoftDelete, "30")],
                FormProblem::BadSpan(Field::SoftDelete),
            ),
            (
                PolicyKind::Retention,
                vec![(Field::SoftDelete, "0d"), (Field::Recoverable, "true")],
                FormProblem::ZeroNeedsRecoveryOff,
            ),
            (
                PolicyKind::Caching,
                vec![(Field::HotSpan, "7d"), (Field::HotWindows, "2021 to 2022")],
                FormProblem::BadWindow("2021 to 2022".into()),
            ),
            (
                PolicyKind::AutoDelete,
                vec![(Field::ExpiryDate, "2020-01-01")],
                FormProblem::DateInPast,
            ),
            (
                PolicyKind::RowLevelSecurity,
                vec![(Field::RowSecurityOn, "true")],
                FormProblem::EmptyQuery,
            ),
            (
                PolicyKind::RowOrder,
                vec![(Field::SortKeys, "TenantId")],
                FormProblem::BadSortKeys,
            ),
        ] {
            assert_eq!(
                command(kind, &pairs, &chain),
                Err(vec![problem]),
                "{kind:?}"
            );
        }
    }

    #[test]
    fn an_editor_exists_wherever_a_policy_can_be_altered() {
        for kind in PolicyKind::ALL {
            for level in [
                Level::Cluster,
                Level::Database,
                Level::Table,
                Level::MaterializedView,
                Level::ExternalTable,
                Level::Column,
            ] {
                let can = kind.caps(level).is_some_and(|caps| caps.alter);
                let has = !fields(kind, level).is_empty();
                assert_eq!(
                    has,
                    can && kind != PolicyKind::RequestClassification,
                    "{kind:?} {level:?}"
                );
            }
        }
    }
}
