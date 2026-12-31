//! A policy change as a command, the command that undoes it, and what
//! follows from it.

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Map, Value, json};

use super::script::{assemble, literal, name};
use super::{
    Effective, Level, PolicyKind, Reading, Scope, ScriptWords, Span, State, Stored, WayBack,
    effective, field, span_value,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// Replaces the whole policy.
    Alter,
    /// Changes the named properties, or adds to a list.
    AlterMerge,
    /// Removes the policy, so the parent's or the default applies.
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SortKey {
    pub column: String,
    pub ascending: bool,
}

/// The part of the command after the policy's name.
#[derive(Clone, Debug, PartialEq)]
pub enum Body {
    /// Nothing: a delete.
    None,
    Json(Value),
    Retention {
        soft_delete: Span,
        recoverable: bool,
    },
    Caching {
        hot: Span,
        windows: Vec<(DateTime<Utc>, DateTime<Utc>)>,
    },
    RowOrder(Vec<SortKey>),
    RowSecurity {
        enabled: bool,
        query: String,
    },
    Flag(bool),
    Encoding(String),
    Classification {
        enabled: bool,
        function: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub kind: PolicyKind,
    pub scope: Scope,
    pub verb: Verb,
    pub body: Body,
}

/// Why no script was written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The value it would replace could not be read, so there is no way
    /// back to write and no telling what would be lost.
    CurrentUnknown,
    /// The documentation gives no such command for this policy here.
    NotOffered,
}

impl Change {
    pub fn command(&self) -> String {
        let verb = match self.verb {
            Verb::Alter => ".alter",
            Verb::AlterMerge => ".alter-merge",
            Verb::Delete => ".delete",
        };
        let head = format!(
            "{verb} {} policy {}",
            self.scope.reference(),
            self.kind.keyword()
        );
        let body = match &self.body {
            Body::None => return head,
            Body::Json(json) => literal(&json.to_string()),
            Body::Retention {
                soft_delete,
                recoverable,
            } => format!(
                "softdelete = {} recoverability = {}",
                soft_delete.kql(),
                if *recoverable { "enabled" } else { "disabled" }
            ),
            Body::Caching { hot, windows } => {
                let day = |t: &DateTime<Utc>| t.to_rfc3339_opts(SecondsFormat::AutoSi, true);
                let mut out = format!("hot = {}", hot.kql());
                for (from, to) in windows {
                    out.push_str(&format!(
                        ", hot_window = datetime({}) .. datetime({})",
                        day(from),
                        day(to)
                    ));
                }
                out
            }
            Body::RowOrder(keys) => {
                let keys: Vec<String> = keys
                    .iter()
                    .map(|key| {
                        let order = if key.ascending { "asc" } else { "desc" };
                        format!("{} {order}", name(&key.column))
                    })
                    .collect();
                format!("({})", keys.join(", "))
            }
            Body::RowSecurity { enabled, query } => format!(
                "{} {}",
                if *enabled { "enable" } else { "disable" },
                literal(query)
            ),
            Body::Flag(on) => on.to_string(),
            Body::Encoding(profile) => format!("type={}", literal(profile)),
            Body::Classification { enabled, function } => format!(
                "{} <|\n{}",
                literal(&json!({ "IsEnabled": enabled }).to_string()),
                function.trim()
            ),
        };
        format!("{head} {body}")
    }

    /// The reviewed script. `chain` is the policy as read at this scope and
    /// its parents, nearest first.
    pub fn script(&self, chain: &[Reading], words: &ScriptWords) -> Result<String, Refused> {
        let caps = self
            .kind
            .caps(self.scope.level())
            .ok_or(Refused::NotOffered)?;
        let offered = match self.verb {
            Verb::Alter => caps.alter,
            Verb::AlterMerge => caps.merge,
            Verb::Delete => caps.delete,
        };
        if !offered {
            return Err(Refused::NotOffered);
        }
        let current = chain
            .first()
            .filter(|reading| reading.scope == self.scope)
            .ok_or(Refused::CurrentUnknown)?;
        let back =
            way_back(self.kind, &self.scope, &current.state).ok_or(Refused::CurrentUnknown)?;
        Ok(assemble(&self.command(), &back, words))
    }
}

/// The command that puts `state` back. `None` when it was never read.
pub fn way_back(kind: PolicyKind, scope: &Scope, state: &State) -> Option<WayBack> {
    let stored = match state {
        State::Unreadable(_) => return None,
        State::Set(stored) => stored,
        State::Unset => {
            let caps = kind.caps(scope.level())?;
            let body = Body::None;
            return Some(if caps.delete {
                command(kind, scope, Verb::Delete, body)
            } else if kind == PolicyKind::Encoding {
                // The default profile; the command needs a `type`.
                command(kind, scope, Verb::Alter, Body::Encoding("Null".to_string()))
            } else {
                WayBack::ValueOnly("null".to_string())
            });
        }
    };
    let body = match kind {
        PolicyKind::Caching => {
            parse_caching(stored).map(|(hot, windows)| Body::Caching { hot, windows })
        }
        PolicyKind::RowOrder => row_order(stored).map(Body::RowOrder),
        PolicyKind::RowLevelSecurity => stored.enabled().and_then(|enabled| {
            Some(Body::RowSecurity {
                enabled,
                query: stored.field("Query")?.as_str()?.to_string(),
            })
        }),
        PolicyKind::RestrictedViewAccess | PolicyKind::IngestionTime => {
            stored.enabled().map(Body::Flag)
        }
        PolicyKind::RequestClassification => stored.enabled().and_then(|enabled| {
            Some(Body::Classification {
                enabled,
                function: stored
                    .field("ClassificationFunction")?
                    .as_str()?
                    .to_string(),
            })
        }),
        // The stored form is the resolved profile, not the profile's name.
        PolicyKind::Encoding | PolicyKind::Mirroring => None,
        _ => stored
            .json
            .as_ref()
            .map(|json| Body::Json(writable(kind, json))),
    };
    Some(match body {
        Some(body) => command(kind, scope, Verb::Alter, body),
        None => WayBack::ValueOnly(stored.text.clone()),
    })
}

fn command(kind: PolicyKind, scope: &Scope, verb: Verb, body: Body) -> WayBack {
    WayBack::Command(
        Change {
            kind,
            scope: scope.clone(),
            verb,
            body,
        }
        .command(),
    )
}

/// `json` without the properties the service fills in itself.
pub(super) fn writable(kind: PolicyKind, json: &Value) -> Value {
    let keep = |key: &str| match kind {
        PolicyKind::Update => !key.eq_ignore_ascii_case("OwnerPrincipalDetails"),
        PolicyKind::ManagedIdentity => {
            key.eq_ignore_ascii_case("ObjectId") || key.eq_ignore_ascii_case("AllowedUsages")
        }
        _ => true,
    };
    match json {
        Value::Array(items) => items.iter().map(|item| writable(kind, item)).collect(),
        Value::Object(object)
            if matches!(kind, PolicyKind::Update | PolicyKind::ManagedIdentity) =>
        {
            Value::Object(
                object
                    .iter()
                    .filter(|(key, _)| keep(key))
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect::<Map<_, _>>(),
            )
        }
        other => other.clone(),
    }
}

type Windows = Vec<(DateTime<Utc>, DateTime<Utc>)>;

/// The hot span and extra windows, or `None` when any part of the policy is
/// something the documented command cannot say. Losing a window silently
/// would send that data to cold storage.
pub(super) fn parse_caching(stored: &Stored) -> Option<(Span, Windows)> {
    let hot = stored.period("DataHotSpan")?;
    if let Some(index) = stored.field("IndexHotSpan").filter(|v| !v.is_null())
        && span_value(index)? != hot
    {
        return None;
    }
    let windows = match stored.field("HotWindows") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(window).collect::<Option<_>>()?,
        Some(_) => return None,
    };
    Some((hot, windows))
}

fn window(item: &Value) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let time = |names: [&str; 3]| {
        names
            .into_iter()
            .find_map(|name| field(item, name)?.as_str())
            .and_then(parse_time)
    };
    Some((
        time(["MinValue", "Min", "Start"])?,
        time(["MaxValue", "Max", "End"])?,
    ))
}

/// A UTC time from a date, or a date and time.
pub(crate) fn parse_time(text: &str) -> Option<DateTime<Utc>> {
    let text = text.trim();
    DateTime::parse_from_rfc3339(text)
        .map(|t| t.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            [
                "%Y-%m-%dT%H:%M:%S%.f",
                "%Y-%m-%d %H:%M:%S%.f",
                "%Y-%m-%d %H:%M",
            ]
            .into_iter()
            .find_map(|format| chrono::NaiveDateTime::parse_from_str(text, format).ok())
            .or_else(|| {
                chrono::NaiveDate::parse_from_str(text, "%Y-%m-%d")
                    .ok()?
                    .and_hms_opt(0, 0, 0)
            })
            .map(|t| t.and_utc())
        })
}

/// The sort keys as the service answers them:
/// `{"Keys":[{"ColumnName":"at","SortDirection":1}]}`, where 1 is descending.
pub(super) fn row_order(stored: &Stored) -> Option<Vec<SortKey>> {
    let Some(keys) = stored.field("Keys") else {
        return parse_row_order(&stored.text);
    };
    keys.as_array()?
        .iter()
        .map(|key| {
            Some(SortKey {
                column: field(key, "ColumnName")?.as_str()?.to_string(),
                ascending: match field(key, "SortDirection")?.as_i64()? {
                    0 => true,
                    1 => false,
                    _ => return None,
                },
            })
        })
        .collect()
}

/// `(TenantId asc, Timestamp desc)`, with or without the brackets. `None`
/// for anything whose meaning is not certain, a quoted name included.
pub fn parse_row_order(text: &str) -> Option<Vec<SortKey>> {
    let text = text.trim().trim_matches('"').trim();
    let text = text
        .strip_prefix('(')
        .and_then(|t| t.strip_suffix(')'))
        .unwrap_or(text);
    text.split(',')
        .map(|key| {
            let (column, order) = key.trim().rsplit_once(char::is_whitespace)?;
            let column = column.trim();
            let plain = !column.is_empty()
                && column
                    .chars()
                    .all(|c| c.is_alphanumeric() || matches!(c, '_' | ' ' | '-' | '.'));
            let ascending = match order.to_ascii_lowercase().as_str() {
                "asc" => true,
                "desc" => false,
                _ => return None,
            };
            plain.then(|| SortKey {
                column: column.to_string(),
                ascending,
            })
        })
        .collect()
}

/// What a change does, for the user to read before running it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Consequence {
    /// `.alter`: properties not named go back to their defaults.
    ReplacesAll,
    /// `.alter-merge` on an object: the rest stays.
    KeepsRest,
    /// `.alter-merge` on a list: entries are added to the ones there.
    AddsToList,
    /// `.delete`: the parent's value, or the default, takes over.
    FallsBack,
    /// Tables without a policy of their own follow this one.
    ReachesTables,
    ReachesCluster,
    /// Data between the two ages is deleted.
    RetentionShorter {
        from: Span,
        to: Span,
    },
    RetentionLonger,
    RetentionNothingKept,
    /// The old or new period is not known, so it may be shorter.
    RetentionUnclear,
    RecoveryOff,
    /// Turning it on for one table can turn it on for the database.
    RecoverySpreads,
    CacheSmaller {
        from: Span,
        to: Span,
    },
    CacheLarger {
        from: Span,
        to: Span,
    },
    CacheUnclear,
    /// Applies to everyone, database admins included.
    RowsHidden,
    RowsShown,
    ViewRestricted,
    ViewOpened,
    /// This many update policy entries stop running.
    UpdatesRemoved(usize),
    /// A failing query can block ingestion into the source table.
    UpdateCanBlock,
    UpdateNotTransactional,
    UpdateDuplicates,
    TableWillBeDropped {
        even_with_data: bool,
    },
    CalloutsRemoved(usize),
    CalloutsWidened,
    IdentitiesRemoved(usize),
    TagsRemoved,
    StreamingOff,
    BatchingFast,
    PartitioningWork,
    NewDataOnly,
    /// The documentation asks to talk to support first.
    AskSupport,
    SharedCapacity,
    ClassifiesRequests,
}

impl Consequence {
    /// Data or access can be lost.
    pub fn is_danger(self) -> bool {
        matches!(
            self,
            Self::RetentionShorter { .. }
                | Self::RetentionNothingKept
                | Self::RetentionUnclear
                | Self::RowsShown
                | Self::ViewOpened
                | Self::UpdatesRemoved(_)
                | Self::TableWillBeDropped { .. }
                | Self::CalloutsRemoved(_)
                | Self::IdentitiesRemoved(_)
        )
    }
}

fn period(kind: PolicyKind, stored: &Stored) -> Option<Span> {
    match kind {
        PolicyKind::Caching => stored.period("DataHotSpan"),
        _ => {
            stored.json.as_ref()?;
            match stored.field("SoftDeletePeriod") {
                None | Some(Value::Null) => Some(Span::DEFAULT_RETENTION),
                Some(value) => span_value(value),
            }
        }
    }
}

/// The period in force over `chain`; `None` when it cannot be told.
fn period_of(kind: PolicyKind, chain: &[Reading]) -> Option<Span> {
    match effective(kind, chain) {
        // A delete at the top of the chain leaves the default.
        None | Some(Effective::ServiceDefault) => Some(if kind == PolicyKind::Caching {
            Span::MAX
        } else {
            Span::DEFAULT_RETENTION
        }),
        Some(Effective::Own(stored) | Effective::Inherited(_, stored)) => period(kind, stored),
        Some(Effective::Combined(_) | Effective::Unknown(..)) => None,
    }
}

/// How many entries of the stored list the new one no longer has.
fn removed(stored: Option<&Stored>, body: &Body, keys: &[&str]) -> usize {
    let identity = |item: &Value| -> Vec<String> {
        keys.iter()
            .map(|key| field(item, key).map(Value::to_string).unwrap_or_default())
            .collect()
    };
    let kept: Vec<Vec<String>> = match body {
        Body::Json(Value::Array(items)) => items.iter().map(identity).collect(),
        _ => Vec::new(),
    };
    stored
        .and_then(Stored::array)
        .into_iter()
        .flatten()
        .filter(|item| !kept.contains(&identity(item)))
        .count()
}

/// Every consequence of `change`, given the policy as read nearest first.
pub fn consequences(change: &Change, chain: &[Reading]) -> Vec<Consequence> {
    use Consequence as C;
    let Change {
        kind,
        scope,
        verb,
        body,
    } = change;
    let own = chain.first().and_then(|reading| reading.state.stored());
    let list = matches!(body, Body::Json(Value::Array(_)));
    let mut out = vec![match verb {
        Verb::Alter => C::ReplacesAll,
        Verb::AlterMerge if list => C::AddsToList,
        Verb::AlterMerge => C::KeepsRest,
        Verb::Delete => C::FallsBack,
    }];
    match scope.level() {
        Level::Database if *kind != PolicyKind::ManagedIdentity => out.push(C::ReachesTables),
        Level::Cluster => out.push(C::ReachesCluster),
        _ => {}
    }
    let replaces = *verb != Verb::AlterMerge;
    let new_items = match body {
        Body::Json(Value::Array(items)) => &items[..],
        _ => &[],
    };
    match kind {
        PolicyKind::Retention => retention(change, chain, &mut out),
        PolicyKind::Caching => {
            let after = match body {
                Body::Caching { hot, .. } => Some(*hot),
                _ => period_of(*kind, chain.get(1..).unwrap_or_default()),
            };
            match (period_of(*kind, chain), after) {
                (Some(from), Some(to)) if to < from => out.push(C::CacheSmaller { from, to }),
                (Some(from), Some(to)) if to > from => out.push(C::CacheLarger { from, to }),
                (Some(_), Some(_)) => {}
                _ => out.push(C::CacheUnclear),
            }
        }
        PolicyKind::RowLevelSecurity => {
            let on = matches!(body, Body::RowSecurity { enabled: true, .. });
            let was_on = own.is_some_and(|s| s.enabled() != Some(false));
            if on {
                out.push(C::RowsHidden);
            } else if was_on {
                out.push(C::RowsShown);
            }
        }
        PolicyKind::RestrictedViewAccess => {
            if *body == Body::Flag(true) {
                out.push(C::ViewRestricted);
            } else if own.is_some_and(|s| s.enabled() != Some(false)) {
                out.push(C::ViewOpened);
            }
        }
        PolicyKind::Update => {
            let gone = removed(own, body, &["Source", "Query"]);
            if replaces && gone > 0 {
                out.push(C::UpdatesRemoved(gone));
            }
            if !new_items.is_empty() {
                out.push(C::UpdateCanBlock);
                if !replaces {
                    out.push(C::UpdateDuplicates);
                }
                let transactional = |item: &Value| {
                    field(item, "IsTransactional").and_then(Value::as_bool) == Some(true)
                };
                if !new_items.iter().all(transactional) {
                    out.push(C::UpdateNotTransactional);
                }
            }
        }
        PolicyKind::Callout => {
            let gone = removed(own, body, &["CalloutType", "CalloutUriRegex", "CanCall"]);
            if replaces && gone > 0 {
                out.push(C::CalloutsRemoved(gone));
            }
            if new_items
                .iter()
                .any(|i| field(i, "CanCall").and_then(Value::as_bool) == Some(true))
            {
                out.push(C::CalloutsWidened);
            }
        }
        PolicyKind::ManagedIdentity => {
            let gone = removed(own, body, &["ObjectId", "AllowedUsages"]);
            if replaces && gone > 0 {
                out.push(C::IdentitiesRemoved(gone));
            }
        }
        PolicyKind::AutoDelete if *verb != Verb::Delete => {
            let even_with_data = match body {
                Body::Json(json) => {
                    field(json, "DeleteIfNotEmpty").and_then(Value::as_bool) == Some(true)
                }
                _ => false,
            };
            out.push(C::TableWillBeDropped { even_with_data });
        }
        PolicyKind::ExtentTagsRetention if *verb != Verb::Delete => out.push(C::TagsRemoved),
        PolicyKind::StreamingIngestion => {
            let on = match body {
                Body::Json(json) => {
                    field(json, "IsEnabled").and_then(Value::as_bool) != Some(false)
                }
                _ => false,
            };
            if !on && own.is_some_and(|s| s.enabled() == Some(true)) {
                out.push(C::StreamingOff);
            }
        }
        PolicyKind::IngestionBatching => {
            let wait = match body {
                Body::Json(json) => field(json, "MaximumBatchingTimeSpan").and_then(span_value),
                _ => None,
            };
            if wait.is_some_and(|wait| wait < Span::seconds(60)) {
                out.push(C::BatchingFast);
            }
        }
        PolicyKind::Partitioning if *verb != Verb::Delete => out.push(C::PartitioningWork),
        PolicyKind::RowOrder | PolicyKind::Encoding => out.push(C::NewDataOnly),
        PolicyKind::Merge | PolicyKind::Sharding | PolicyKind::QueryWeakConsistency => {
            out.push(C::AskSupport);
        }
        PolicyKind::Capacity | PolicyKind::Sandbox => out.push(C::SharedCapacity),
        PolicyKind::RequestClassification => out.push(C::ClassifiesRequests),
        _ => {}
    }
    out
}

fn retention(change: &Change, chain: &[Reading], out: &mut Vec<Consequence>) {
    use Consequence as C;
    let kind = PolicyKind::Retention;
    let before = period_of(kind, chain);
    let after = match (&change.body, change.verb) {
        (Body::Retention { soft_delete, .. }, _) => Some(*soft_delete),
        (Body::Json(json), Verb::AlterMerge) if field(json, "SoftDeletePeriod").is_none() => before,
        (Body::Json(json), _) => period(kind, &Stored::new(json.to_string())),
        _ => period_of(kind, chain.get(1..).unwrap_or_default()),
    };
    match (before, after) {
        (_, Some(to)) if to.is_zero() => out.push(C::RetentionNothingKept),
        (Some(from), Some(to)) if to < from => out.push(C::RetentionShorter { from, to }),
        (Some(from), Some(to)) if to > from => out.push(C::RetentionLonger),
        (Some(_), Some(_)) => {}
        _ => out.push(C::RetentionUnclear),
    }
    let recoverable = match &change.body {
        Body::Retention { recoverable, .. } => Some(*recoverable),
        Body::Json(json) => field(json, "Recoverability")
            .and_then(Value::as_str)
            .map(|text| text.eq_ignore_ascii_case("enabled")),
        _ => None,
    };
    match recoverable {
        Some(false) => out.push(C::RecoveryOff),
        Some(true) if change.scope.level() != Level::Database => out.push(C::RecoverySpreads),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::super::script::tests::live;
    use super::super::tests::{database, denied, set, table, unset};
    use super::*;

    fn change(kind: PolicyKind, verb: Verb, body: Body) -> Change {
        Change {
            kind,
            scope: table(),
            verb,
            body,
        }
    }

    fn keep(days: i64) -> Change {
        change(
            PolicyKind::Retention,
            Verb::AlterMerge,
            Body::Retention {
                soft_delete: Span::days(days),
                recoverable: true,
            },
        )
    }

    fn retention_chain() -> Vec<Reading> {
        vec![set(
            table(),
            r#"{"SoftDeletePeriod":"365.00:00:00","Recoverability":"Enabled"}"#,
        )]
    }

    #[test]
    fn commands_follow_the_documented_syntax() {
        let time = |text| parse_time(text).expect("time");
        for (change, expected) in [
            (
                keep(30),
                ".alter-merge table ['T'] policy retention softdelete = 30d recoverability = enabled",
            ),
            (
                change(
                    PolicyKind::Caching,
                    Verb::Alter,
                    Body::Caching {
                        hot: Span::days(30),
                        windows: vec![(time("2021-01-01"), time("2021-02-01"))],
                    },
                ),
                ".alter table ['T'] policy caching hot = 30d, hot_window = datetime(2021-01-01T00:00:00Z) .. datetime(2021-02-01T00:00:00Z)",
            ),
            (
                change(
                    PolicyKind::RowOrder,
                    Verb::Alter,
                    Body::RowOrder(vec![SortKey {
                        column: "TenantId".into(),
                        ascending: false,
                    }]),
                ),
                ".alter table ['T'] policy roworder (['TenantId'] desc)",
            ),
            (
                change(
                    PolicyKind::RowLevelSecurity,
                    Verb::Alter,
                    Body::RowSecurity {
                        enabled: true,
                        query: "T | where U == 'x'".into(),
                    },
                ),
                r".alter table ['T'] policy row_level_security enable 'T | where U == \'x\''",
            ),
            (
                change(PolicyKind::Retention, Verb::Delete, Body::None),
                ".delete table ['T'] policy retention",
            ),
        ] {
            assert_eq!(change.command(), expected);
        }
    }

    #[test]
    fn a_script_runs_one_command_and_carries_the_old_value() {
        let script = keep(30)
            .script(&retention_chain(), &ScriptWords::default())
            .expect("script");
        assert_eq!(live(&script), [keep(30).command()]);
        assert!(script.contains("// .alter table ['T'] policy retention '{"));
        assert!(script.contains("365.00:00:00"));
        // Where nothing was set, the way back is to remove it again.
        let script = keep(30)
            .script(&[unset(table())], &ScriptWords::default())
            .expect("script");
        assert!(script.contains("// .delete table ['T'] policy retention"));
    }

    #[test]
    fn nothing_is_written_over_a_value_nobody_read() {
        let words = ScriptWords::default();
        for chain in [vec![], vec![denied(table())], vec![unset(database())]] {
            assert_eq!(
                keep(30).script(&chain, &words),
                Err(Refused::CurrentUnknown)
            );
        }
        let merge = change(PolicyKind::Caching, Verb::AlterMerge, Body::None);
        assert_eq!(
            merge.script(&[unset(table())], &words),
            Err(Refused::NotOffered)
        );
    }

    #[test]
    fn a_shorter_period_is_measured_against_what_is_in_force() {
        let shorter = |change: &Change, chain: &[Reading]| {
            consequences(change, chain)
                .into_iter()
                .find(|c| matches!(c, Consequence::RetentionShorter { .. }))
        };
        assert!(shorter(&keep(30), &retention_chain()).is_some());
        assert!(shorter(&keep(400), &retention_chain()).is_none());
        // Nothing on the table: the database's period is the one that shrinks.
        let year = r#"{"SoftDeletePeriod":"365.00:00:00"}"#;
        assert!(shorter(&keep(30), &[unset(table()), set(database(), year)]).is_some());
        // Deleting the table's policy can shorten retention too.
        let delete = change(PolicyKind::Retention, Verb::Delete, Body::None);
        let week = r#"{"SoftDeletePeriod":"7.00:00:00"}"#;
        let mut chain = retention_chain();
        chain.push(set(database(), week));
        assert_eq!(
            shorter(&delete, &chain),
            Some(Consequence::RetentionShorter {
                from: Span::days(365),
                to: Span::days(7)
            })
        );
        chain[1] = denied(database());
        assert!(consequences(&delete, &chain).contains(&Consequence::RetentionUnclear));
    }

    #[test]
    fn a_replaced_list_counts_what_it_drops() {
        let old = r#"[{"Source":"A","Query":"F"},{"Source":"B","Query":"G"}]"#;
        let new = Body::Json(json!([{ "Source": "A", "Query": "F" }]));
        let chain = [set(table(), old)];
        let replace = change(PolicyKind::Update, Verb::Alter, new.clone());
        assert!(consequences(&replace, &chain).contains(&Consequence::UpdatesRemoved(1)));
        let add = change(PolicyKind::Update, Verb::AlterMerge, new);
        let found = consequences(&add, &chain);
        assert!(found.contains(&Consequence::AddsToList));
        assert!(
            !found
                .iter()
                .any(|c| matches!(c, Consequence::UpdatesRemoved(_)))
        );
        let delete = change(PolicyKind::Update, Verb::Delete, Body::None);
        assert!(consequences(&delete, &chain).contains(&Consequence::UpdatesRemoved(2)));
    }

    #[test]
    fn a_caching_policy_that_cannot_be_rewritten_is_kept_as_text() {
        let known = Stored::new(r#"{"DataHotSpan":{"Value":"30.00:00:00"},"HotWindows":[]}"#);
        assert_eq!(parse_caching(&known), Some((Span::days(30), vec![])));
        for odd in [
            r#"{"DataHotSpan":"1.00:00:00","IndexHotSpan":"2.00:00:00"}"#,
            r#"{"DataHotSpan":"1.00:00:00","HotWindows":[{"From":"2021-01-01"}]}"#,
            r#"{"HotWindows":[]}"#,
        ] {
            assert_eq!(
                way_back(PolicyKind::Caching, &table(), &State::Set(Stored::new(odd))),
                Some(WayBack::ValueOnly(odd.to_string()))
            );
        }
    }

    #[test]
    fn properties_the_service_fills_in_are_not_sent_back() {
        let update = json!([{ "Source": "A", "Query": "F", "OwnerPrincipalDetails": {} }]);
        assert_eq!(
            writable(PolicyKind::Update, &update),
            json!([{ "Source": "A", "Query": "F" }])
        );
        let identity = json!([{ "ObjectId": "o", "AllowedUsages": "All", "ClientId": "c" }]);
        assert_eq!(
            writable(PolicyKind::ManagedIdentity, &identity),
            json!([{ "ObjectId": "o", "AllowedUsages": "All" }])
        );
    }

    #[test]
    fn row_order_reads_only_what_is_certain() {
        assert_eq!(
            parse_row_order("(TenantId asc, Time Stamp desc)").map(|keys| keys.len()),
            Some(2)
        );
        for odd in [
            "",
            "TenantId",
            "TenantId up",
            "['a, b'] asc",
            r#"[{"a":1}]"#,
        ] {
            assert_eq!(parse_row_order(odd), None, "{odd}");
        }
    }

    #[test]
    fn row_order_and_encoding_have_a_way_back() {
        let stored = Stored::new(
            r#"{"Keys":[{"ColumnName":"v w","SortDirection":0},{"ColumnName":"at","SortDirection":1}]}"#,
        );
        assert_eq!(
            way_back(PolicyKind::RowOrder, &table(), &State::Set(stored)),
            Some(WayBack::Command(
                ".alter table ['T'] policy roworder (['v w'] asc, ['at'] desc)".into()
            ))
        );
        let column = Scope::Column {
            table: "T".into(),
            column: "c".into(),
        };
        assert_eq!(
            way_back(PolicyKind::Encoding, &column, &State::Unset),
            Some(WayBack::Command(
                ".alter column ['T'].['c'] policy encoding type='Null'".into()
            ))
        );
    }

    #[test]
    fn turning_protection_off_is_a_danger() {
        let off = change(
            PolicyKind::RowLevelSecurity,
            Verb::Alter,
            Body::RowSecurity {
                enabled: false,
                query: "T".into(),
            },
        );
        let on = [set(table(), r#"{"IsEnabled":true,"Query":"T"}"#)];
        let found = consequences(&off, &on);
        assert!(found.contains(&Consequence::RowsShown));
        assert!(found.iter().any(|c| c.is_danger()));
        let open = change(PolicyKind::RestrictedViewAccess, Verb::Delete, Body::None);
        assert!(consequences(&open, &[set(table(), "true")]).contains(&Consequence::ViewOpened));
    }
}
