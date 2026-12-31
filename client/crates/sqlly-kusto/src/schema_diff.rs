//! Compares two [`Schema`]s and writes the script that brings one to the
//! other.
//!
//! Two rules hold throughout. An object that is missing from a side that was
//! not read in full is [`Change::Unknown`], never removed or added. And no
//! command that deletes anything, or may, is left live in the script.

use std::collections::BTreeSet;

use sqlly_lang::kql::lexer::{TokenKind, lex};

use crate::entity_graph::update_rules;
use crate::mapping::{Mapping, MappingKind};
use crate::policies::parse_time;
use crate::schema_script::{
    Column, Definition, EXECUTE, HIDDEN_SECRET, ObjectKey, ObjectKind, Owner, Schema, TableDef,
    UnreadReason, ViewDef, column_docs_command, comment, create_commands, drop_command,
    export_is_off, export_parts, ordered, timespan_seconds, unquote, unread_line,
};
use crate::text::{entity, string_literal};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Change {
    /// Only in the source; the script creates it.
    Added,
    Changed,
    /// Only in the target.
    Removed,
    /// Missing from a side that could not be read in full.
    Unknown,
}

/// One way in which a changed object differs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Detail {
    ColumnAdded(String),
    ColumnRemoved(String),
    ColumnType {
        column: String,
        from: String,
        to: String,
    },
    /// The same columns in another order, which no command can change
    /// without rewriting the table.
    ColumnOrder,
    ColumnDocs,
    Folder,
    Docstring,
    /// The body, query, mapping or policy text.
    Text,
    /// A materialized view reads another table.
    ViewSource,
    /// Lookback and other options of a view, or a function's view flag.
    Options,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Difference {
    pub key: ObjectKey,
    pub change: Change,
    /// Only for [`Change::Changed`].
    pub details: Vec<Detail>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diff {
    pub differences: Vec<Difference>,
    pub same: usize,
    pub source_complete: bool,
    pub target_complete: bool,
}

impl Diff {
    pub fn is_complete(&self) -> bool {
        self.source_complete && self.target_complete
    }

    pub fn count(&self, change: Change) -> usize {
        self.differences
            .iter()
            .filter(|d| d.change == change)
            .count()
    }
}

/// What it takes to make `target` like `source`.
pub fn compare(source: &Schema, target: &Schema) -> Diff {
    let mut diff = Diff {
        source_complete: source.is_complete(),
        target_complete: target.is_complete(),
        ..Diff::default()
    };
    let keys: BTreeSet<&ObjectKey> = source.objects.keys().chain(target.objects.keys()).collect();
    for key in keys {
        let (change, details) = match (source.objects.get(key), target.objects.get(key)) {
            (Some(from), Some(to)) => {
                let details = details(key, from, to);
                if details.is_empty() {
                    diff.same += 1;
                    continue;
                }
                (Change::Changed, details)
            }
            (Some(_), None) if target.may_hide(key) => (Change::Unknown, Vec::new()),
            (Some(_), None) => (Change::Added, Vec::new()),
            (None, _) if source.may_hide(key) => (Change::Unknown, Vec::new()),
            (None, _) => (Change::Removed, Vec::new()),
        };
        diff.differences.push(Difference {
            key: key.clone(),
            change,
            details,
        });
    }
    diff
}

/// How `new` differs from `old`.
fn details(key: &ObjectKey, new: &Definition, old: &Definition) -> Vec<Detail> {
    let mut out = Vec::new();
    let mut note = |differs: bool, detail: Detail| {
        if differs {
            out.push(detail);
        }
    };
    match (new, old) {
        (Definition::Table(new), Definition::Table(old)) => {
            for column in &new.columns {
                match old.columns.iter().find(|c| c.name == column.name) {
                    None => note(true, Detail::ColumnAdded(column.name.clone())),
                    Some(had) => note(
                        had.data_type != column.data_type,
                        Detail::ColumnType {
                            column: column.name.clone(),
                            from: had.data_type.clone(),
                            to: column.data_type.clone(),
                        },
                    ),
                }
            }
            for column in &old.columns {
                note(
                    !new.columns.iter().any(|c| c.name == column.name),
                    Detail::ColumnRemoved(column.name.clone()),
                );
            }
            let shared = |a: &TableDef, b: &TableDef| -> Vec<String> {
                a.columns
                    .iter()
                    .filter(|c| b.columns.iter().any(|x| x.name == c.name))
                    .map(|c| c.name.clone())
                    .collect()
            };
            note(shared(new, old) != shared(old, new), Detail::ColumnOrder);
            note(!changed_docs(new, old).is_empty(), Detail::ColumnDocs);
            note(new.folder != old.folder, Detail::Folder);
            note(new.docstring != old.docstring, Detail::Docstring);
        }
        (Definition::Function(new), Definition::Function(old)) => {
            note(
                !same_text(&new.parameters, &old.parameters) || !same_text(&new.body, &old.body),
                Detail::Text,
            );
            note(new.folder != old.folder, Detail::Folder);
            note(new.docstring != old.docstring, Detail::Docstring);
            note(new.view != old.view, Detail::Options);
        }
        (Definition::MaterializedView(new), Definition::MaterializedView(old)) => {
            note(
                new.source != old.source || new.source_is_view != old.source_is_view,
                Detail::ViewSource,
            );
            note(!same_text(&new.query, &old.query), Detail::Text);
            note(new.folder != old.folder, Detail::Folder);
            note(new.docstring != old.docstring, Detail::Docstring);
            let (new, old) = (view_options(new), view_options(old));
            let same_options = new.len() == old.len()
                && new
                    .iter()
                    .zip(&old)
                    .all(|(a, b)| a.0 == b.0 && same_text(&a.1, &b.1));
            note(!same_options, Detail::Options);
        }
        (Definition::Mapping { json: new }, Definition::Mapping { json: old }) => {
            note(!same_mapping(&key.format, new, old), Detail::Text);
        }
        (
            Definition::Policy { tail: new, merge },
            Definition::Policy {
                tail: old,
                merge: old_merge,
            },
        ) => note(
            !same_policy(
                &key.name,
                (new.as_str(), *merge),
                (old.as_str(), *old_merge),
            ),
            Detail::Text,
        ),
        (Definition::ExternalTable { tail: new }, Definition::ExternalTable { tail: old })
        | (
            Definition::ContinuousExport { tail: new },
            Definition::ContinuousExport { tail: old },
        ) => {
            note(!same_text(new, old), Detail::Text);
        }
        // A key's kind decides its definition, so the two always match.
        _ => note(true, Detail::Text),
    }
    out
}

/// The columns of `new` whose description must be set, with the text to set.
/// A description the source lost is set to nothing.
fn changed_docs(new: &TableDef, old: &TableDef) -> Vec<Column> {
    new.columns
        .iter()
        .filter(|column| {
            let had = old
                .columns
                .iter()
                .find(|c| c.name == column.name)
                .map_or("", |c| c.docstring.as_str());
            had != column.docstring
        })
        .cloned()
        .collect()
}

/// Equal but for spacing, comments and the way strings are quoted. A secret
/// the cluster hides equals any text in its place.
fn same_text(a: &str, b: &str) -> bool {
    let words = |text: &str| -> Vec<String> {
        lex(text)
            .into_iter()
            .filter(|t| !t.kind.is_trivia() && t.kind != TokenKind::Semicolon)
            .map(|t| {
                let word = t.text(text);
                match t.kind {
                    // Marked, so `'a'` and `a` stay different.
                    TokenKind::String => {
                        format!("'{}", unquote(word).unwrap_or_else(|| word.to_string()))
                    }
                    _ => word.to_string(),
                }
            })
            .collect()
    };
    let (a, b) = (words(a), words(b));
    a.len() == b.len() && a.iter().zip(&b).all(|(a, b)| masked_eq(a, b))
}

/// Equal when `['a']` and `a` are one name.
fn same_names(a: &str, b: &str) -> bool {
    let plain = |text: &str| {
        let tokens: Vec<_> = lex(text)
            .into_iter()
            .filter(|t| !t.kind.is_trivia())
            .collect();
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(token) = tokens.get(at) {
            let quoted = match tokens.get(at..at + 3) {
                Some([open, name, close])
                    if open.kind == TokenKind::LBracket
                        && name.kind == TokenKind::String
                        && close.kind == TokenKind::RBracket =>
                {
                    unquote(name.text(text))
                }
                _ => None,
            };
            at += if quoted.is_some() { 3 } else { 1 };
            out.push(quoted.unwrap_or_else(|| token.text(text).to_string()));
        }
        out
    };
    plain(a) == plain(b)
}

/// What a view's query groups by: everything after its last `by`.
fn grouping(query: &str) -> &str {
    lex(query)
        .iter()
        .rev()
        .find(|t| t.kind == TokenKind::Ident && t.text(query).eq_ignore_ascii_case("by"))
        .map_or("", |t| &query[t.end..])
}

/// The seconds in `1d` or `time(1.00:00:00)`.
fn span_seconds(literal: &str) -> Option<f64> {
    let text = literal.trim();
    let inner = ["time(", "timespan("]
        .into_iter()
        .find_map(|open| text.strip_prefix(open)?.strip_suffix(')'));
    timespan_seconds(inner.unwrap_or(text))
}

/// A view's options in one spelling, without those that say the default.
fn view_options(view: &ViewDef) -> Vec<(&str, String)> {
    view.options
        .iter()
        .filter_map(|(name, value)| {
            let value = match name.as_str() {
                "lookback" => match span_seconds(value) {
                    Some(seconds) => format!("{seconds}s"),
                    None => value.clone(),
                },
                "autoupdateschema" => value.to_ascii_lowercase(),
                _ => value.clone(),
            };
            let default = matches!(
                (name.as_str(), value.as_str()),
                ("lookback", "0s" | "time(null)") | ("autoupdateschema", "false")
            );
            (!default).then_some((name.as_str(), value))
        })
        .collect()
}

/// `new` with the options it no longer has spelled out as cleared:
/// `.create-or-alter` keeps what it is not told about.
fn with_resets(new: &ViewDef, old: &ViewDef) -> ViewDef {
    let mut view = new.clone();
    let mut reset = |name: &str, value: &str| {
        view.options.insert(name.to_string(), value.to_string());
    };
    if new.folder.is_empty() && !old.folder.is_empty() {
        reset("folder", "''");
    }
    if new.docstring.is_empty() && !old.docstring.is_empty() {
        reset("docstring", "''");
    }
    let gone = |name: &str| old.options.contains_key(name) && !new.options.contains_key(name);
    if gone("autoupdateschema") {
        reset("autoupdateschema", "false");
    }
    if gone("lookback") {
        // Clears the lookback column as well. A lookback of 0d is refused.
        reset("lookback", "time(null)");
    } else if gone("lookback_column") {
        reset("lookback_column", "''");
    }
    view
}

fn masked_eq(a: &str, b: &str) -> bool {
    a == b || fits_mask(a, b) || fits_mask(b, a)
}

/// Whether `text` is `mask` with something in place of each hidden secret.
fn fits_mask(mask: &str, text: &str) -> bool {
    let mut parts = mask.split(HIDDEN_SECRET);
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return false;
    };
    for part in middle {
        let Some(at) = rest.find(part) else {
            return false;
        };
        rest = &rest[at + part.len()..];
    }
    rest.ends_with(last)
}

fn same_json(a: &str, b: &str) -> bool {
    match (
        serde_json::from_str::<serde_json::Value>(a),
        serde_json::from_str::<serde_json::Value>(b),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => masked_eq(a, b),
    }
}

/// Equal in what they map, whether written with `Properties` or in the older
/// form without. An external table's mapping may not name its format.
fn same_mapping(format: &str, a: &str, b: &str) -> bool {
    let read = |text| {
        MappingKind::ALL
            .into_iter()
            .filter(|kind| format.is_empty() || kind.keyword() == format)
            .find_map(|kind| Mapping::parse(kind, text))
    };
    match (read(a), read(b)) {
        (Some(a), Some(b)) => a == b,
        _ => same_json(a, b),
    }
}

/// The JSON a policy's text holds, when it is JSON.
fn policy_json(tail: &str) -> Option<serde_json::Value> {
    let mut json = String::new();
    for token in lex(tail).into_iter().filter(|t| !t.kind.is_trivia()) {
        json.push_str(&unquote(token.text(tail))?);
    }
    serde_json::from_str(&json).ok()
}

/// `json` without what the service adds to it: empty properties, where the
/// policy came from, and an update policy's switches that are off.
fn tidy(name: &str, json: serde_json::Value) -> serde_json::Value {
    use serde_json::Value;
    match json {
        Value::Array(items) => items.into_iter().map(|item| tidy(name, item)).collect(),
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .filter(|(field, value)| match field.as_str() {
                    "Origin" => false,
                    "IsTransactional" | "PropagateIngestionProperties" if name == "update" => {
                        *value != Value::Bool(false)
                    }
                    _ => !value.is_null(),
                })
                .map(|(field, value)| (field, tidy(name, value)))
                .collect(),
        ),
        other => other,
    }
}

/// Seconds of data and of index kept hot, and the extra windows, from
/// `hot = 5d` or the service's `hotdata = time(5.00:00:00) hotindex = …`.
type Caching = (
    Option<f64>,
    Option<f64>,
    BTreeSet<(chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>)>,
);

fn caching(tail: &str) -> Option<Caching> {
    let mut out: Caching = (None, None, BTreeSet::new());
    let mut rest = tail;
    let between = |c: char| c == ',' || c.is_whitespace();
    loop {
        rest = rest.trim_start_matches(between);
        if rest.is_empty() {
            return (out.0.is_some() && out.1.is_some()).then_some(out);
        }
        let (name, after) = rest.split_once('=')?;
        let after = after.trim_start();
        if name.trim().eq_ignore_ascii_case("hot_window") {
            let (from, after) = after.split_once(')')?;
            let (to, after) = after.trim_start().strip_prefix("..")?.split_once(')')?;
            let time = |text: &str| parse_time(text.trim().strip_prefix("datetime(")?);
            out.2.insert((time(from)?, time(to)?));
            rest = after;
            continue;
        }
        let end = if after.starts_with("time(") || after.starts_with("timespan(") {
            after.find(')')? + 1
        } else {
            after.find(between).unwrap_or(after.len())
        };
        let seconds = Some(span_seconds(&after[..end])?);
        match name.trim().to_ascii_lowercase().as_str() {
            "hot" => (out.0, out.1) = (seconds, seconds),
            "hotdata" => out.0 = seconds,
            "hotindex" => out.1 = seconds,
            _ => return None,
        }
        rest = &after[end..];
    }
}

fn same_policy(name: &str, new: (&str, bool), old: (&str, bool)) -> bool {
    match name {
        "caching" => {
            if let (Some(new), Some(old)) = (caching(new.0), caching(old.0)) {
                return new == old;
            }
        }
        "roworder" => return same_names(new.0, old.0),
        "restricted_view_access" => return new.0.trim().eq_ignore_ascii_case(old.0.trim()),
        _ => {}
    }
    if name == "retention"
        && let (Some(new), Some(old)) = (retention(new.0), retention(old.0))
    {
        return new == old;
    }
    if name == "update"
        && let (Some(new), Some(old)) = (update_rules(new.0), update_rules(old.0))
        && new.len() == old.len()
        && new
            .iter()
            .zip(&old)
            .any(|(a, b)| (a.enabled, &a.source) != (b.enabled, &b.source))
    {
        return false;
    }
    let json = |tail: &str| policy_json(tail).map(|json| tidy(name, json));
    match (json(new.0), json(old.0)) {
        // A merge names only what it sets.
        (Some(serde_json::Value::Object(new_set)), Some(serde_json::Value::Object(old_set)))
            if new.1 && !old.1 =>
        {
            new_set
                .iter()
                .all(|(field, value)| old_set.get(field) == Some(value))
        }
        (Some(new), Some(old)) => new == old,
        _ => same_text(new.0, old.0),
    }
}

/// Kusto keeps data this long when no policy says otherwise: 1,000 years.
const DEFAULT_RETENTION_SECONDS: f64 = 365_000.0 * 86_400.0;

/// Seconds data is kept and whether it can be recovered, from either form of
/// a retention policy. `None` in a place the text does not set.
fn retention(tail: &str) -> Option<(Option<f64>, Option<bool>)> {
    if let Some(serde_json::Value::Object(fields)) = policy_json(tail) {
        let field = |name: &str| {
            fields
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value)
        };
        let keep = match field("SoftDeletePeriod") {
            None => None,
            Some(value) => Some(timespan_seconds(value.as_str()?)?),
        };
        let recover = match field("Recoverability") {
            None => None,
            Some(value) => Some(is_enabled(value.as_str()?)?),
        };
        return Some((keep, recover));
    }
    // `softdelete = 10d recoverability = enabled`
    let lower = tail.to_ascii_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| c.is_whitespace() || c == '=')
        .filter(|w| !w.is_empty())
        .collect();
    let mut out = (None, None);
    for pair in words.chunks(2) {
        match pair {
            ["softdelete", value] => out.0 = Some(timespan_seconds(value)?),
            ["recoverability", value] => out.1 = Some(is_enabled(value)?),
            _ => return None,
        }
    }
    (out != (None, None)).then_some(out)
}

fn is_enabled(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "enabled" => Some(true),
        "disabled" => Some(false),
        _ => None,
    }
}

/// Seconds data of `owner` is kept: its own policy, else the database's,
/// else the default. `None` when a policy is there but cannot be read, or
/// may be.
fn kept_seconds(schema: &Schema, owner: &Owner) -> Option<f64> {
    let database = Owner::Database;
    let mut owners = vec![owner];
    if *owner != database {
        owners.push(&database);
    }
    for owner in owners {
        let key = ObjectKey::policy(owner.clone(), "retention");
        match schema.objects.get(&key) {
            Some(Definition::Policy { tail, .. }) => {
                if let Some(seconds) = retention(tail)?.0 {
                    return Some(seconds);
                }
            }
            _ if schema.may_hide(&key) => return None,
            _ => {}
        }
    }
    Some(DEFAULT_RETENTION_SECONDS)
}

// ---- the deploy script -------------------------------------------------------

/// Why a command is commented out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Held {
    /// Deletes data, for good.
    LosesData,
    /// May delete data; which it is depends on something the schema does not
    /// tell.
    MayLoseData,
    /// Deletes a definition, not data.
    RemovesDefinition,
    /// Shows rows to people who cannot see them now, or may.
    OpensAccess,
    /// Would start to write outside the database, or somewhere else.
    StartsExport,
    /// The cluster shows a secret as asterisks.
    NeedsSecret,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldStep {
    pub key: ObjectKey,
    pub held: Held,
    pub why: String,
    pub commands: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeployPlan {
    /// In the order to run them.
    pub commands: Vec<String>,
    pub held: Vec<HeldStep>,
    /// Differences no command can settle.
    pub notes: Vec<String>,
    /// What to know about a command that is ready to run.
    pub hints: Vec<String>,
}

/// The commands that bring `target`, the database called `database`, to
/// `source`.
pub fn plan(diff: &Diff, source: &Schema, target: &Schema, database: &str) -> DeployPlan {
    let mut plan = DeployPlan::default();
    let find = |key: &ObjectKey, change: Change| {
        diff.differences
            .iter()
            .find(|d| d.key == *key && d.change == change)
    };
    for key in ordered(source) {
        let new = &source.objects[key];
        if find(key, Change::Added).is_some() {
            let commands = create_commands(key, new, database);
            // A new table has no data to lose, so its policies are safe.
            let empty = key
                .parent()
                .is_some_and(|parent| find(&parent, Change::Added).is_some());
            let risk = if empty {
                None
            } else {
                risk(key, (source, new), (target, None))
            };
            let held = if new.hides_a_secret() {
                Some(needs_secret(risk))
            } else {
                risk
            };
            if let Definition::MaterializedView(view) = new {
                let kind = if view.source_is_view {
                    ObjectKind::MaterializedView
                } else {
                    ObjectKind::Table
                };
                // A source this script creates has no rows to miss.
                if find(&ObjectKey::new(kind, view.source.as_str()), Change::Added).is_none() {
                    plan.hints.push(format!(
                        "The materialized view {} is new and starts empty: it covers only rows loaded into {} after it is created. To include the rows that are there now, create it with .create async materialized-view and backfill = true instead.",
                        key.name, view.source
                    ));
                }
            }
            plan.push(key, held, commands);
            continue;
        }
        if let Some(difference) = find(key, Change::Changed)
            && let Some(old) = target.objects.get(key)
        {
            change_steps(
                &mut plan,
                difference,
                (source, new),
                (target, old),
                database,
            );
        }
    }
    // Users of an object go before the object itself.
    for key in ordered(target).into_iter().rev() {
        if find(key, Change::Removed).is_none() {
            continue;
        }
        // It goes with its table.
        if key
            .parent()
            .is_some_and(|parent| find(&parent, Change::Removed).is_some())
        {
            continue;
        }
        if let Some(held) = access_risk(key, None, target.objects.get(key).and_then(policy_tail)) {
            plan.push(key, Some(held), vec![drop_command(key, database)]);
            continue;
        }
        let (held, why) = match key.kind {
            ObjectKind::Table | ObjectKind::MaterializedView => {
                (Held::LosesData, "Deletes it with all its data.")
            }
            ObjectKind::Policy if key.name == "retention" => (
                Held::MayLoseData,
                "Falls back to the database's policy, which may keep data for less time.",
            ),
            ObjectKind::Policy if key.name == "caching" => (
                Held::RemovesDefinition,
                "Falls back to the database's policy, which may keep less data in the hot cache. No data is deleted.",
            ),
            _ => (Held::RemovesDefinition, "Deletes the definition."),
        };
        plan.push(
            key,
            Some((held, why.to_string())),
            vec![drop_command(key, database)],
        );
    }
    plan
}

/// The secret comes first, but what else the step does must not get lost.
fn needs_secret(risk: Option<(Held, String)>) -> (Held, String) {
    let mut why = format!("Replace {HIDDEN_SECRET} with the real secret first.");
    if let Some((_, risk)) = risk {
        why.push(' ');
        why.push_str(&risk);
    }
    (Held::NeedsSecret, why)
}

impl DeployPlan {
    fn push(&mut self, key: &ObjectKey, held: Option<(Held, String)>, commands: Vec<String>) {
        match held {
            None => self.commands.extend(commands),
            Some((held, why)) => self.held.push(HeldStep {
                key: key.clone(),
                held,
                why,
                commands,
            }),
        }
    }
}

/// Why creating `new`, or putting it in the place of `old`, must wait for
/// the user.
fn risk(
    key: &ObjectKey,
    (source, new): (&Schema, &Definition),
    (target, old): (&Schema, Option<&Definition>),
) -> Option<(Held, String)> {
    match (new, old) {
        (Definition::Policy { tail, .. }, old) => policy_risk(key, source, target)
            .or_else(|| access_risk(key, Some(tail), old.and_then(policy_tail))),
        (Definition::ContinuousExport { tail }, None) => export_risk(tail, None),
        (
            Definition::ContinuousExport { tail },
            Some(Definition::ContinuousExport { tail: old }),
        ) => export_risk(tail, Some(old)),
        (Definition::ExternalTable { .. }, Some(_)) => redirect_risk(key, target),
        _ => None,
    }
}

fn policy_tail(definition: &Definition) -> Option<&str> {
    match definition {
        Definition::Policy { tail, .. } => Some(tail),
        _ => None,
    }
}

/// Whether a row level security policy is on, and its query, from either form
/// of the policy.
fn row_security(tail: &str) -> Option<(bool, String)> {
    if let Some(serde_json::Value::Object(fields)) = policy_json(tail) {
        let field = |name: &str| {
            fields
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value)
        };
        let query = field("Query").and_then(|query| query.as_str());
        return Some((
            field("IsEnabled")?.as_bool()?,
            query.unwrap_or_default().to_string(),
        ));
    }
    // `enable "query"`
    let tokens: Vec<_> = lex(tail)
        .into_iter()
        .filter(|t| !t.kind.is_trivia())
        .collect();
    let on = match tokens.first()?.text(tail).to_ascii_lowercase().as_str() {
        "enable" => true,
        "disable" => false,
        _ => return None,
    };
    let query = tokens
        .iter()
        .filter(|t| t.kind == TokenKind::String)
        .filter_map(|t| unquote(t.text(tail)))
        .collect();
    Some((on, query))
}

/// Why putting the policy `new`, or none, in the place of `old` could show
/// rows to people who cannot see them now.
fn access_risk(key: &ObjectKey, new: Option<&str>, old: Option<&str>) -> Option<(Held, String)> {
    let old = old?;
    let what = match key.owner {
        Owner::MaterializedView(_) => "view",
        _ => "table",
    };
    let why = match key.name.as_str() {
        "restricted_view_access" => {
            let on = |tail: &str| !tail.trim().eq_ignore_ascii_case("false");
            if !on(old) || new.is_some_and(on) {
                return None;
            }
            format!("People without the UnrestrictedViewer role can then read the {what}.")
        }
        "row_level_security" => {
            let old = row_security(old);
            let new = new.map_or(Some((false, String::new())), row_security);
            match (old, new) {
                (Some((false, _)), _) => return None,
                (_, Some((false, _))) => {
                    format!("Everyone who can read the {what} then sees all its rows.")
                }
                (Some((_, old)), Some((_, new))) if same_text(&new, &old) => return None,
                _ => "Changes the query that decides who sees which rows. It may show rows that are hidden now."
                    .to_string(),
            }
        }
        _ => return None,
    };
    Some((Held::OpensAccess, why))
}

/// Why an export with the text `new` in the place of `old` starts to write,
/// or writes something else.
fn export_risk(new: &str, old: Option<&str>) -> Option<(Held, String)> {
    if export_is_off(new) {
        return None;
    }
    let table = |tail: &str| export_parts(tail).map(|(table, _)| table);
    let why = match old {
        None => "Starts to write files to the external table's storage.".to_string(),
        Some(old) if export_is_off(old) => {
            "Is turned off now. This turns it on, and it starts to write files to the external table's storage."
                .to_string()
        }
        Some(old) => match (table(old), table(new)) {
            (Some(old), Some(new)) if old != new => {
                format!("Writes to the external table {new} from then on, instead of {old}.")
            }
            _ => "Changes what this running export writes to the external table's storage."
                .to_string(),
        },
    };
    Some((Held::StartsExport, why))
}

/// Why changing the external table `key` could send the files of an export
/// to another place.
fn redirect_risk(key: &ObjectKey, target: &Schema) -> Option<(Held, String)> {
    let writers: Vec<&str> = target
        .objects
        .iter()
        .filter_map(|(export, definition)| match definition {
            Definition::ContinuousExport { tail } if !export_is_off(tail) => export_parts(tail)
                .is_none_or(|(table, _)| table == key.name)
                .then_some(export.name.as_str()),
            _ => None,
        })
        .collect();
    let unread = target.unread.iter().any(|u| {
        !matches!(u.reason, UnreadReason::OtherKind(_))
            && u.kind
                .is_none_or(|kind| kind == ObjectKind::ContinuousExport)
    });
    let why = if !writers.is_empty() {
        format!(
            "Continuous exports write to this table: {}. If the new definition names another place, their files go there.",
            writers.join(", ")
        )
    } else if unread {
        "Could not tell whether a continuous export writes to this table. If one does, its files go to the place named here."
            .to_string()
    } else {
        return None;
    };
    Some((Held::StartsExport, why))
}

/// Why setting this policy could delete data that is there now.
fn policy_risk(key: &ObjectKey, source: &Schema, target: &Schema) -> Option<(Held, String)> {
    if key.kind != ObjectKind::Policy {
        return None;
    }
    match key.name.as_str() {
        "auto_delete" => Some((
            Held::LosesData,
            "Deletes the table on the policy's expiry date.".to_string(),
        )),
        "retention" => {
            let days = |seconds: f64| match seconds / 86_400.0 {
                1.0 => "1 day".to_string(),
                many if many >= 1.0 => format!("{many:.0} days"),
                _ => format!("{:.0} hours", seconds / 3_600.0),
            };
            match (
                kept_seconds(source, &key.owner),
                kept_seconds(target, &key.owner),
            ) {
                (Some(new), Some(old)) if new >= old => None,
                (Some(new), Some(old)) => Some((
                    Held::LosesData,
                    format!(
                        "Keeps data for {} instead of {}. Older data is deleted.",
                        days(new),
                        days(old)
                    ),
                )),
                _ => Some((
                    Held::MayLoseData,
                    "Could not tell whether this keeps data for less time than now.".to_string(),
                )),
            }
        }
        _ => None,
    }
}

fn change_steps(
    plan: &mut DeployPlan,
    difference: &Difference,
    (source, new): (&Schema, &Definition),
    (target, old): (&Schema, &Definition),
    database: &str,
) {
    let key = &difference.key;
    let name = entity(&key.name);
    let has = |detail: &Detail| difference.details.contains(detail);
    if let (Definition::Table(new), Definition::Table(old)) = (new, old) {
        let added: Vec<String> = new
            .columns
            .iter()
            .filter(|c| has(&Detail::ColumnAdded(c.name.clone())))
            .map(|c| format!("{}:{}", entity(&c.name), c.data_type))
            .collect();
        if !added.is_empty() {
            plan.commands
                .push(format!(".create-merge table {name} ({})", added.join(", ")));
        }
        if has(&Detail::Folder) {
            plan.commands.push(format!(
                ".alter table {name} folder {}",
                string_literal(&new.folder)
            ));
        }
        if has(&Detail::Docstring) {
            plan.commands.push(format!(
                ".alter table {name} docstring {}",
                string_literal(&new.docstring)
            ));
        }
        let docs = changed_docs(new, old);
        plan.commands.extend(column_docs_command(&key.name, &docs));
        let cleared: Vec<String> = docs
            .iter()
            .filter(|c| c.docstring.is_empty())
            .map(|c| format!("{}:''", entity(&c.name)))
            .collect();
        if !cleared.is_empty() {
            plan.commands.push(format!(
                ".alter-merge table {name} column-docstrings ({})",
                cleared.join(", ")
            ));
        }
        for detail in &difference.details {
            match detail {
                Detail::ColumnType { column, from, to } => plan.push(
                    key,
                    Some((
                        Held::LosesData,
                        format!(
                            "Changes {column} from {from} to {to}. Its existing values become {}, for good.",
                            if to == "string" { "empty" } else { "null" }
                        ),
                    )),
                    vec![format!(
                        ".alter column {name}.{} type={to}",
                        entity(column)
                    )],
                ),
                Detail::ColumnRemoved(column) => plan.push(
                    key,
                    Some((
                        Held::LosesData,
                        format!("Deletes the column {column} with its data."),
                    )),
                    vec![format!(".drop column {name}.{} ifexists", entity(column))],
                ),
                Detail::ColumnOrder => plan.notes.push(format!(
                    "{}: the columns are in another order. Changing that means rewriting the table.",
                    key.name
                )),
                _ => {}
            }
        }
        return;
    }
    let views = match (new, old) {
        (Definition::MaterializedView(new), Definition::MaterializedView(old)) => Some((new, old)),
        _ => None,
    };
    let regrouped =
        views.is_some_and(|(new, old)| !same_names(grouping(&new.query), grouping(&old.query)));
    let mut commands = match views {
        Some((new, old)) if !regrouped && !has(&Detail::ViewSource) => create_commands(
            key,
            &Definition::MaterializedView(with_resets(new, old)),
            database,
        ),
        _ => create_commands(key, new, database),
    };
    let risk = risk(key, (source, new), (target, Some(old)));
    let held = if new.hides_a_secret() {
        Some(needs_secret(risk))
    } else if has(&Detail::ViewSource) {
        // `.create-or-alter` refuses another source.
        commands.insert(0, drop_command(key, database));
        Some((
            Held::LosesData,
            "Reads another table now, so the view is deleted and starts empty.".to_string(),
        ))
    } else if regrouped {
        // `.create-or-alter` refuses other group keys as well.
        commands.insert(0, drop_command(key, database));
        Some((
            Held::LosesData,
            "Groups by something else now, so the view is deleted and starts empty.".to_string(),
        ))
    } else if key.kind == ObjectKind::MaterializedView && has(&Detail::Text) {
        Some((
            Held::MayLoseData,
            "If the new query renames or drops a column, what the view holds in it is lost."
                .to_string(),
        ))
    } else {
        risk
    };
    plan.push(key, held, commands);
}

/// The first line of a script that was decided from what `database` held at
/// `when`: its steps are only as safe as that state is recent.
pub fn read_note(database: &str, when: &str) -> String {
    comment(&format!(
        "{database} was read at {when}. Compare again if it may have changed since."
    ))
}

/// `plan` as a script to review and run in the database called `database`.
pub fn deploy_script(
    plan: &DeployPlan,
    diff: &Diff,
    source: &Schema,
    target: &Schema,
    database: &str,
) -> String {
    let mut out = comment(&format!(
        "Makes the database {database} like {}. Run it in {database}.",
        source.label
    ));
    if !diff.is_complete() {
        out.push_str(&comment(
            "INCOMPLETE. These parts could not be compared, so they are not in this script:",
        ));
        for (side, schema) in [("source", source), ("target", target)] {
            for unread in &schema.unread {
                out.push_str(&comment(&format!("  {side}: {}", unread_line(unread))));
            }
        }
        for difference in &diff.differences {
            if difference.change == Change::Unknown {
                out.push_str(&comment(&format!(
                    "  Only seen on one side, left alone: {}",
                    difference.key.display()
                )));
            }
        }
    }
    for note in &plan.notes {
        out.push_str(&comment(&format!("Not changed. {note}")));
    }
    for hint in &plan.hints {
        out.push_str(&comment(&format!("Note. {hint}")));
    }
    if plan.commands.is_empty() {
        out.push_str(&comment("Nothing to run as it stands."));
    } else {
        out.push('\n');
        out.push_str(EXECUTE);
        for command in &plan.commands {
            out.push_str(command);
            out.push_str("\n\n");
        }
    }
    for (kinds, title) in [
        (
            &[Held::LosesData, Held::MayLoseData][..],
            "DATA LOSS. These steps delete data, or may. They cannot be undone. Check each one, then remove its comment marks and run it by itself.",
        ),
        (
            &[Held::RemovesDefinition][..],
            "REMOVALS. These objects exist only in the target.",
        ),
        (
            &[Held::OpensAccess][..],
            "ACCESS. These steps show rows to people who cannot see them now, or may. Check who can read the table, then remove the comment marks and run each step by itself.",
        ),
        (
            &[Held::StartsExport, Held::NeedsSecret][..],
            "FINISH BY HAND.",
        ),
    ] {
        let steps: Vec<&HeldStep> = plan
            .held
            .iter()
            .filter(|s| kinds.contains(&s.held))
            .collect();
        if steps.is_empty() {
            continue;
        }
        out.push('\n');
        out.push_str(&comment(&format!("==== {title}")));
        for step in steps {
            out.push('\n');
            out.push_str(&comment(&format!("{}: {}", step.key.display(), step.why)));
            for command in &step.commands {
                out.push_str(&comment(command));
            }
        }
    }
    if !source.principals.is_empty() {
        out.push('\n');
        out.push_str(&comment(&format!(
            "Access is not compared, so these role grants of {} are left out. Review before you grant them:",
            source.label
        )));
        for command in &source.principals {
            out.push_str(&comment(command));
        }
    }
    out
}

// ---- copying data ------------------------------------------------------------

/// Commands that copy every table's rows from `source_database` to
/// `target_database` on the same cluster, one asynchronous command a table.
///
/// Each reads nothing unless it runs in the target, and is refused when it
/// already ran, so neither the wrong tab nor a second click doubles data.
/// The tag that does this also stops the second part of a split copy, which
/// is why the script asks for a tag per part.
pub fn data_copy_script(
    source: &Schema,
    target: &Schema,
    source_database: &str,
    target_database: &str,
) -> String {
    let mut out = comment(&format!(
        "Copies the rows of {source_database} into {target_database}. Run the schema script first. Then select one command at a time and run it in {target_database}."
    ));
    out.push_str(&comment("Rows are added to what a table already holds."));
    out.push_str(&comment(
        "Each one returns an operation ID at once; .show operations tells when it is done. One command should move at most about 1 GB: split a larger table with a where clause on ingestion_time().",
    ));
    out.push_str(&comment(
        "Give each part of a split table its own tag: change it the same way in tags and in ingestIfNotExists. With an unchanged tag, every part after the first is skipped and the copy is incomplete.",
    ));
    if !source.is_complete() {
        out.push_str(&comment(
            "INCOMPLETE. Some tables of the source could not be read and may be missing here.",
        ));
    }
    if !target.is_complete() {
        out.push_str(&comment(
            "INCOMPLETE. Parts of the target could not be read. Tables whose columns are unknown there are commented out.",
        ));
    }
    let tag = format!("sqlly-copy:{source_database}");
    let list = |value: &str| string_literal(&serde_json::json!([value]).to_string());
    let filled = filled_by_policy(source, target);
    for (key, definition) in &source.objects {
        let Definition::Table(from) = definition else {
            continue;
        };
        let to = match target.objects.get(key) {
            Some(Definition::Table(to)) => Some(to),
            _ => None,
        };
        // Rows go in by position: the target's columns, then the ones the
        // schema script adds at the end.
        let mut columns: Vec<&Column> = to.map_or(Vec::new(), |to| to.columns.iter().collect());
        for column in &from.columns {
            if !columns.iter().any(|c| c.name == column.name) {
                columns.push(column);
            }
        }
        let mut mismatch = (to.is_none() && target.may_hide(key)).then(|| {
            "The table's columns in the target could not be read. Rows go in by position, so check that the target has these columns in this order."
                .to_string()
        });
        let list_columns: Vec<String> = columns
            .iter()
            .map(|c| {
                let name = entity(&c.name);
                match from.columns.iter().find(|x| x.name == c.name) {
                    Some(x) if x.data_type == c.data_type => name,
                    Some(x) => {
                        mismatch = Some(format!(
                            "{} is {} in the source and {} in the target.",
                            c.name, x.data_type, c.data_type
                        ));
                        name
                    }
                    None if c.data_type == "string" => format!("{name} = ''"),
                    None => format!("{name} = {}(null)", c.data_type),
                }
            })
            .collect();
        let table = entity(&key.name);
        let command = format!(
            ".set-or-append async {table} with (tags = {}, ingestIfNotExists = {}) <|\ndatabase({}).{table}\n| where current_database() =~ {}\n| project {}",
            list(&format!("ingest-by:{tag}")),
            list(&tag),
            string_literal(source_database),
            string_literal(target_database),
            list_columns.join(", ")
        );
        let held = mismatch.or_else(|| {
            filled.contains(&key.name).then(|| {
                "Left out because an update policy can fill this table from another one copied here, and copying both would then store rows twice. If that other table no longer holds all the rows, copy this one too, and keep its update policy turned off in the target until both copies are done."
                    .to_string()
            })
        });
        out.push('\n');
        match held {
            None => {
                out.push_str(&command);
                out.push('\n');
            }
            Some(why) => {
                out.push_str(&comment(&format!("{}: {why}", key.name)));
                out.push_str(&comment(&command));
            }
        }
    }
    out
}

/// Tables that an enabled update policy fills, on either side. One whose
/// policy cannot be read counts: a copy could double its rows.
fn filled_by_policy(source: &Schema, target: &Schema) -> BTreeSet<String> {
    source
        .objects
        .iter()
        .chain(&target.objects)
        .filter_map(|(key, definition)| match (&key.owner, definition) {
            (Owner::Table(table), Definition::Policy { tail, .. }) if key.name == "update" => {
                update_rules(tail)
                    .is_none_or(|rules| rules.iter().any(|r| r.enabled))
                    .then(|| table.clone())
            }
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema_script::Unread;

    fn schema(label: &str, text: &str) -> Schema {
        let mut schema = Schema {
            label: label.to_string(),
            ..Schema::default()
        };
        schema.read_script(text);
        assert!(schema.is_complete(), "{:?}", schema.unread);
        schema
    }

    fn deploy(source: &Schema, target: &Schema) -> String {
        let diff = compare(source, target);
        deploy_script(
            &plan(&diff, source, target, "Prod"),
            &diff,
            source,
            target,
            "Prod",
        )
    }

    /// The commands a run of `script` would send.
    fn live(script: &str) -> String {
        script
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn spacing_quotes_and_hidden_secrets_are_no_difference() {
        let a = schema(
            "a",
            ".create function F() { T | where a == \"x\" }\n.create external table X (a:string) kind=storage dataformat=csv (h@'https://a;*****')\n.alter table T policy retention '{\"SoftDeletePeriod\":\"10.00:00:00\",\"Recoverability\":\"Enabled\"}'",
        );
        let b = schema(
            "b",
            ".create-or-alter function F () {\n T\n | where a == 'x' // same\n}\n.create external table X (a:string) kind=storage dataformat=csv (h@'https://a;key')\n.alter table T policy retention softdelete = 10d recoverability = enabled",
        );
        assert_eq!(compare(&a, &b).differences, vec![]);
        let c = schema("c", ".create function F() { T | where a == x }");
        assert_eq!(compare(&c, &a).count(Change::Changed), 1);
    }

    /// The left texts are how a live cluster scripts what the right ones set.
    #[test]
    fn the_services_spelling_of_a_policy_or_view_is_no_difference() {
        let cluster = schema(
            "cluster",
            ".alter table T policy caching hotdata = time(5.00:00:00) hotindex = time(5.00:00:00), hot_window = datetime(2021-01-01T00:00:00.0000000Z) .. datetime(2021-02-01T00:00:00.0000000Z)\n\
             .alter tables (['T']) policy restricted_view_access True\n\
             .alter table T policy roworder (['a b'] asc, ['c'] desc)\n\
             .alter table T policy update @'[{\"IsEnabled\":true,\"Source\":\"S\",\"Query\":\"F\",\"IsTransactional\":false,\"PropagateIngestionProperties\":false,\"ManagedIdentity\":null}]'\n\
             .alter table T policy merge @'{\"MaxRangeInHours\":24,\"Origin\":\"Default\"}'\n\
             .create materialized-view with (lookback = time(1.00:00:00), autoupdateschema = false) V on table T { T | summarize count() by c }\n\
             .create table T ingestion json mapping 'm' '[{\"column\":\"c\",\"path\":\"$.c\",\"datatype\":\"long\"}]'\n\
             .create-or-alter external table X mapping \"e\" '[{\"Properties\":{\"Ordinal\":\"1\"},\"column\":\"ts\",\"datatype\":\"\"}]'",
        );
        let files = schema(
            "files",
            ".alter table T policy caching hot = 5d, hot_window = datetime(2021-01-01) .. datetime(2021-02-01)\n\
             .alter table T policy restricted_view_access true\n\
             .alter table T policy roworder (['a b'] asc, c desc)\n\
             .alter table T policy update '[{\"IsEnabled\":true,\"Source\":\"S\",\"Query\":\"F\"}]'\n\
             .alter table T policy merge '{\"MaxRangeInHours\":24}'\n\
             .create materialized-view with (lookback=1d) V on table T { T | summarize count() by c }\n\
             .create table T ingestion json mapping 'm' '[{\"Column\":\"c\",\"Datatype\":\"long\",\"Properties\":{\"Path\":\"$.c\"}}]'\n\
             .create external table X mapping 'e' '[{\"Column\":\"ts\",\"Properties\":{\"Ordinal\":\"1\"}}]'",
        );
        assert_eq!(compare(&files, &cluster).differences, vec![]);
        for changed in [
            ".alter table T policy caching hot = 5d",
            ".alter table T policy caching hotdata = 5d hotindex = 6d, hot_window = datetime(2021-01-01) .. datetime(2021-02-01)",
            ".alter table T policy restricted_view_access false",
            ".alter table T policy roworder (['a b'] asc, c asc)",
        ] {
            let mut other = files.clone();
            other.read_script(changed);
            let found = compare(&other, &cluster);
            assert_eq!(found.count(Change::Changed), 1, "{changed}");
        }
    }

    #[test]
    fn a_view_loses_the_options_it_no_longer_has() {
        let view = |with: &str, query: &str| {
            schema(
                "x",
                &format!(
                    ".create table T (a:int, b:int)\n.create materialized-view {with} V on table T {{ T | summarize count() by {query} }}"
                ),
            )
        };
        let old = view(
            "with (folder='f', docstring='d', lookback=1d, lookback_column='a', autoupdateschema=true)",
            "a",
        );
        let script = deploy(&view("", "['a']"), &old);
        // The query is only spelled differently, but that is still a change.
        assert!(
            script.contains(
                "with (autoupdateschema = false, docstring = '', folder = '', lookback = time(null)) ['V']"
            ),
            "{script}"
        );
        assert!(!script.contains(".drop materialized-view"), "{script}");
        let script = deploy(&view("with (lookback=1d)", "a"), &old);
        assert!(script.contains("lookback_column = ''"), "{script}");
        // The service refuses to change what a view groups by.
        let script = deploy(&view("", "a, b"), &old);
        assert!(script.contains("// .drop materialized-view ['V'] ifexists"));
        assert!(!live(&script).contains("materialized-view"), "{script}");
    }

    #[test]
    fn nothing_that_deletes_is_left_live() {
        let source = schema(
            "Dev",
            ".create table T (a:long, c:string)\n.create materialized-view V on table T { T | summarize count() by c }\n.alter table T policy retention softdelete = 1d",
        );
        let target = schema(
            "Prod",
            ".create table T (a:string, b:string)\n.create table Gone (x:int)\n.alter table Gone policy caching hot = 1d\n.create function Old() { Gone }\n.create materialized-view V on table Gone { Gone | summarize count() by x }",
        );
        let script = deploy(&source, &target);
        let live = live(&script);
        assert!(live.contains(".create-merge table ['T'] (['c']:string)"));
        for held in [
            ".alter column ['T'].['a'] type=long",
            ".drop column ['T'].['b'] ifexists",
            ".drop table ['Gone'] ifexists",
            ".drop function ['Old'] ifexists",
            ".drop materialized-view ['V'] ifexists",
            ".alter table ['T'] policy retention softdelete = 1d",
        ] {
            assert!(script.contains(&format!("// {held}")), "{held}\n{script}");
            assert!(!live.contains(held), "{held}\n{script}");
        }
        assert!(!live.contains(".drop"), "{script}");
        // The policy goes with its table.
        assert!(!script.contains("policy caching"));
        // The function that reads the table is dropped before it.
        assert!(script.contains("1 day instead of 365000 days"));
    }

    #[test]
    fn longer_retention_is_safe_and_an_unknown_one_is_not() {
        let source = schema(
            "Dev",
            ".create table T (a:int)\n.alter table T policy retention softdelete = 30d",
        );
        let mut target = schema(
            "Prod",
            ".create table T (a:int)\n.alter database P policy retention softdelete = 10d",
        );
        let safe = ".alter table ['T'] policy retention softdelete = 30d";
        assert!(live(&deploy(&source, &target)).contains(safe));
        target.unread.push(Unread {
            kind: Some(ObjectKind::Policy),
            name: Some("retention".to_string()),
            reason: UnreadReason::NotInScript,
        });
        assert!(!live(&deploy(&source, &target)).contains(safe));
        // A new table is empty, whatever its policy.
        assert!(live(&deploy(&source, &schema("Prod", ".create table U (a:int)"))).contains(safe));
    }

    #[test]
    fn an_unread_object_is_neither_dropped_nor_created() {
        let mut source = schema("Dev", ".create table T (a:int)");
        source.unread.push(Unread {
            kind: Some(ObjectKind::Function),
            name: None,
            reason: UnreadReason::Failed("Forbidden".to_string()),
        });
        let mut target = schema(
            "Prod",
            ".create function F() { T }\n.create table Old (a:int)",
        );
        target.unread.push(Unread {
            kind: Some(ObjectKind::Table),
            name: Some("T".to_string()),
            reason: UnreadReason::NotInScript,
        });
        let diff = compare(&source, &target);
        assert!(!diff.is_complete());
        assert_eq!(diff.count(Change::Unknown), 2);
        assert_eq!(diff.count(Change::Removed), 1);
        assert_eq!(diff.count(Change::Added), 0);
        let script = deploy(&source, &target);
        assert!(script.contains("INCOMPLETE"));
        assert!(!script.contains(".drop function"));
        assert!(!script.contains(".create-merge table ['T']"));

        let nothing = Schema {
            unread: vec![Unread {
                kind: None,
                name: None,
                reason: UnreadReason::Failed("Forbidden".to_string()),
            }],
            ..Schema::default()
        };
        assert_eq!(compare(&nothing, &target).count(Change::Removed), 0);
    }

    #[test]
    fn a_hostile_name_cannot_leave_its_comment() {
        let source = schema("Dev\n.drop table X", ".create table T (a:int)");
        let mut target = schema("Prod", ".create table T (a:int)");
        target.objects.insert(
            ObjectKey::new(ObjectKind::Table, "x\n.drop table T\u{2028}.drop table T"),
            Definition::Table(TableDef::default()),
        );
        assert!(!live(&deploy(&source, &target)).contains(".drop"));
    }

    #[test]
    fn a_new_export_waits_and_a_function_change_does_not() {
        let source = schema(
            "Dev",
            ".create function F() { T | take 2 }\n.create continuous-export E to table X <| T",
        );
        let target = schema("Prod", ".create function F() { T | take 1 }");
        let live = live(&deploy(&source, &target));
        assert!(live.contains(".create-or-alter function with (skipvalidation = true) ['F']"));
        assert!(!live.contains("continuous-export"));
    }

    /// The held steps of `source` over `target`, with their reasons.
    fn held(source: &Schema, target: &Schema) -> Vec<(Held, String)> {
        plan(&compare(source, target), source, target, "Prod")
            .held
            .into_iter()
            .map(|step| (step.held, step.why))
            .collect()
    }

    #[test]
    fn an_export_that_starts_or_moves_waits() {
        let export = |table: &str, with: &str| {
            schema(
                "x",
                &format!(
                    ".create-or-alter continuous-export E over (T) to table {table} {with} <| T"
                ),
            )
        };
        let on = export("X", "with (intervalBetweenRuns=1h)");
        let off = export("X", "with (intervalBetweenRuns=1h, isDisabled=true)");
        let moved = export("Y", "with (intervalBetweenRuns=1h)");
        let often = export("X", "with (intervalBetweenRuns=5m)");
        for (source, target, why) in [
            (&on, &off, "This turns it on"),
            (
                &moved,
                &on,
                "Writes to the external table Y from then on, instead of X.",
            ),
            (&often, &on, "Changes what this running export writes"),
        ] {
            let steps = held(source, target);
            assert_eq!(steps.len(), 1, "{why}");
            assert_eq!(steps[0].0, Held::StartsExport);
            assert!(steps[0].1.contains(why), "{}", steps[0].1);
            assert!(!live(&deploy(source, target)).contains("continuous-export"));
        }
        // Nothing is written by an export that is off.
        let empty = schema("x", ".create table T (a:int)");
        assert_eq!(held(&off, &on), []);
        assert!(
            !held(&off, &empty)
                .iter()
                .any(|(h, _)| *h == Held::StartsExport)
        );
        assert!(live(&deploy(&off, &empty)).contains("continuous-export ['E']"));
    }

    #[test]
    fn an_external_table_an_export_writes_to_waits() {
        let table = |place: &str, export: &str| {
            schema(
                "x",
                &format!(
                    ".create external table X (a:string) kind=storage dataformat=csv ('https://{place}')\n{export}"
                ),
            )
        };
        let export = ".create-or-alter continuous-export E to table X <| T";
        let mut steps = held(&table("b", export), &table("a", export));
        let (held_as, why) = steps.pop().expect("a held step");
        assert_eq!((held_as, steps.len()), (Held::StartsExport, 0));
        assert!(why.contains("write to this table: E."), "{why}");
        assert_eq!(held(&table("b", ""), &table("a", "")), []);
        // The place matters just as much when the secret has to be filled in.
        let why = held(&table("b;*****", export), &table("a", export))
            .remove(0)
            .1;
        assert!(why.contains("Replace *****") && why.contains("write to this table"));
        let mut unsure = table("a", "");
        unsure.unread.push(Unread {
            kind: Some(ObjectKind::ContinuousExport),
            name: None,
            reason: UnreadReason::Failed("Forbidden".to_string()),
        });
        let steps = held(&table("b", ""), &unsure);
        assert!(steps[0].1.starts_with("Could not tell"), "{steps:?}");
    }

    #[test]
    fn a_step_that_shows_hidden_rows_waits() {
        let table = |policy: &str| schema("x", &format!(".create table T (a:int)\n{policy}"));
        let secured =
            |rest: &str| table(&format!(".alter table T policy row_level_security {rest}"));
        let restricted = |on: &str| {
            table(&format!(
                ".alter table T policy restricted_view_access {on}"
            ))
        };
        let none = table("");
        let on = secured("enable \"T | where a == 1\"");
        let json = secured("'{\"IsEnabled\":true,\"Query\":\"T | where a == 1\"}'");
        for (source, target, why) in [
            (
                &secured("disable \"T | where a == 1\""),
                &on,
                "sees all its rows",
            ),
            (
                &secured("'{\"IsEnabled\":false,\"Query\":\"\"}'"),
                &json,
                "sees all its rows",
            ),
            (&none, &on, "sees all its rows"),
            (&secured("enable \"T\""), &on, "It may show rows"),
            (
                &restricted("false"),
                &restricted("true"),
                "UnrestrictedViewer",
            ),
            (&none, &restricted("true"), "UnrestrictedViewer"),
        ] {
            let steps = held(source, target);
            assert_eq!(steps.len(), 1, "{why}");
            assert_eq!(steps[0].0, Held::OpensAccess, "{why}");
            assert!(steps[0].1.contains(why), "{}", steps[0].1);
            let script = deploy(source, target);
            assert!(script.contains("==== ACCESS."), "{script}");
            assert!(!live(&script).contains("policy"), "{script}");
        }
        // Hiding more rows needs no warning, and neither does a policy that
        // is off already.
        assert_eq!(held(&on, &none), []);
        assert_eq!(held(&restricted("true"), &restricted("false")), []);
        let gone = held(&none, &restricted("false"));
        assert_eq!(gone[0].0, Held::RemovesDefinition);
    }

    #[test]
    fn a_new_view_over_a_table_with_rows_is_said_to_start_empty() {
        let table = ".create table T (a:int)";
        let view = schema(
            "Dev",
            &format!(
                "{table}\n.create materialized-view V on table T {{ T | summarize count() by a }}"
            ),
        );
        let script = deploy(&view, &schema("Prod", table));
        assert!(script.contains("The materialized view V is new and starts empty"));
        assert!(live(&script).contains("materialized-view ['V']"));
        // Its table is new as well, so there is nothing it could miss.
        let script = deploy(&view, &schema("Prod", ".create table U (a:int)"));
        assert!(!script.contains("starts empty"), "{script}");
    }

    #[test]
    fn a_copy_into_columns_that_were_not_read_waits() {
        let source = schema("Dev", ".create table T (a:int, b:int)");
        let mut target = schema("Prod", ".create table U (a:int)");
        let copies = |target: &Schema| {
            let script = data_copy_script(&source, target, "Dev", "Prod");
            live(&script).matches(".set-or-append").count()
        };
        assert_eq!(copies(&target), 1);
        target.unread.push(Unread {
            kind: Some(ObjectKind::Table),
            name: None,
            reason: UnreadReason::Failed("Forbidden".to_string()),
        });
        assert_eq!(copies(&target), 0);
        let script = data_copy_script(&source, &target, "Dev", "Prod");
        assert!(script.contains("INCOMPLETE. Parts of the target"));
        assert!(script.contains("Rows are added to what a table already holds."));
    }

    #[test]
    fn a_copy_lines_columns_up_and_skips_derived_tables() {
        let source = schema(
            "Dev",
            ".create table T (a:int, b:string, n:long)\n.create table D (a:int)\n.create table W (a:int)\n.alter table D policy update '[{\"IsEnabled\":true,\"Source\":\"T\",\"Query\":\"T\"}]'",
        );
        let target = schema(
            "Prod",
            ".create table T (b:string, x:real, a:int)\n.create table W (a:string)",
        );
        let script = data_copy_script(&source, &target, "De'v", "Prod");
        let live = live(&script);
        assert!(
            live.contains("| project ['b'], ['x'] = real(null), ['a'], ['n']"),
            "{script}"
        );
        assert!(live.contains(r"database('De\'v').['T']"));
        assert!(live.contains("current_database() =~ 'Prod'"));
        assert!(live.contains("ingestIfNotExists"));
        assert_eq!(live.matches(".set-or-append").count(), 1, "{script}");
        // The other table may have dropped rows this one still has.
        assert!(script.contains("no longer holds all the rows, copy this one too"));
        // The same tag would skip every part of a split copy but the first.
        assert!(script.contains("Give each part of a split table its own tag"));
    }

    #[test]
    fn removing_a_caching_policy_is_not_data_loss() {
        let source = schema("Dev", ".create table T (a:int)");
        let target = schema(
            "Prod",
            ".create table T (a:int)\n.alter table T policy caching hot = 1d\n.alter table T policy retention softdelete = 1d",
        );
        let plan = plan(&compare(&source, &target), &source, &target, "Prod");
        let held = |name: &str| {
            plan.held
                .iter()
                .find(|step| step.key.name == name)
                .map(|step| step.held)
        };
        assert_eq!(held("caching"), Some(Held::RemovesDefinition));
        assert_eq!(held("retention"), Some(Held::MayLoseData));
    }

    #[test]
    fn role_grants_left_out_are_named() {
        let grant = ".add database Dev viewers ('aaduser=a@b.com')";
        let mut source = schema("Dev", ".create table T (a:int)");
        let target = schema("Prod", ".create table U (a:int)");
        assert!(!deploy(&source, &target).contains("role grants"));
        source.principals.push(grant.to_string());
        let script = deploy(&source, &target);
        assert!(script.contains(&format!("// {grant}")), "{script}");
        assert!(!live(&script).contains(".add database"));
    }
}
