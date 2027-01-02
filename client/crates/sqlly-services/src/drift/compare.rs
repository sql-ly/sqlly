//! What a live schema has that its baseline has not, and the other way
//! round. An object that is absent counts as dropped only when the login
//! would have seen it.

use std::collections::{BTreeMap, BTreeSet};

use sha2::{Digest as _, Sha256};
use sqlly_lang::DisplayMessage;
use sqlly_lang::sqlmodel::DatabaseType;

use super::baseline::{Baseline, BaselineColumn, BaselineObject};
use crate::SchemaObject;
use crate::admin::schema_plan::{ComparedDifference, DifferenceStatus, comparable_definition};
use crate::admin::schema_risk::{Risk, base_risk};

use super::check::engine::Family;
use super::check::types::{Fit, fit};
use super::collect::empty_schemas;
use super::reason;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DriftKind {
    /// In the baseline, not in the database.
    Missing,
    /// In the database, not in the baseline.
    Extra,
    Changed,
    /// It cannot be told: one side did not see it all.
    Unproven,
}

impl DriftKind {
    pub fn id(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Extra => "extra",
            Self::Changed => "changed",
            Self::Unproven => "unproven",
        }
    }
}

/// A column that differs; `None` on the side that lacks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnChange {
    pub baseline: Option<BaselineColumn>,
    pub live: Option<BaselineColumn>,
}

impl ColumnChange {
    pub fn name(&self) -> &str {
        self.baseline
            .as_ref()
            .or(self.live.as_ref())
            .map_or("", |c| &c.name)
    }

    /// `price: integer NOT NULL -> bigint NOT NULL`.
    pub fn describe(&self) -> String {
        let side = |column: &Option<BaselineColumn>| {
            column.as_ref().map_or_else(|| "-".into(), describe_column)
        };
        format!(
            "{}: {} -> {}",
            self.name(),
            side(&self.baseline),
            side(&self.live)
        )
    }
}

pub fn describe_column(column: &BaselineColumn) -> String {
    let mut out = column.data_type.clone();
    if !column.nullable {
        out.push_str(" NOT NULL");
    }
    if let Some(default) = &column.default {
        out.push_str(&format!(" DEFAULT {default}"));
    }
    if !column.extra.is_empty() {
        out.push_str(&format!(" {}", column.extra));
    }
    out
}

#[derive(Clone, Debug, PartialEq)]
pub struct Drift {
    pub kind: DriftKind,
    pub baseline: Option<BaselineObject>,
    pub live: Option<BaselineObject>,
    pub columns: Vec<ColumnChange>,
    /// Why it cannot be told; empty when it can.
    pub reason: DisplayMessage,
    pub risk: Risk,
}

impl Drift {
    pub fn object(&self) -> &BaselineObject {
        self.baseline
            .as_ref()
            .or(self.live.as_ref())
            .expect("a difference has a side")
    }

    /// One line on what differs.
    pub fn detail(&self) -> String {
        if !self.reason.is_empty() {
            return self.reason.to_string();
        }
        self.columns
            .iter()
            .map(ColumnChange::describe)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    InSync,
    Drifted,
    /// No drift was found, but not everything could be compared.
    NotProven,
}

#[derive(Clone, Debug)]
pub struct Comparison {
    pub engine: DatabaseType,
    pub baseline_version: Option<String>,
    pub live_version: Option<String>,
    pub drifts: Vec<Drift>,
    /// Kinds that were not compared, and why.
    pub not_compared: Vec<(String, DisplayMessage)>,
    /// Why absent objects are not called dropped.
    pub limits: Vec<DisplayMessage>,
    /// Objects of the baseline that were looked for.
    pub compared: usize,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("the baseline is from {baseline} and the connection is {live}")]
pub struct OtherEngine {
    baseline: &'static str,
    live: &'static str,
}

impl Comparison {
    pub fn count(&self, kind: DriftKind) -> usize {
        self.drifts.iter().filter(|d| d.kind == kind).count()
    }

    pub fn outcome(&self) -> Outcome {
        if self.drifts.iter().any(|d| d.kind != DriftKind::Unproven) {
            Outcome::Drifted
        } else if self.drifts.is_empty() && self.not_compared.is_empty() && self.limits.is_empty() {
            Outcome::InSync
        } else {
            Outcome::NotProven
        }
    }

    /// Whether a script made from either would be the same. The fingerprint
    /// leaves out what the baseline says of an object that changed.
    pub fn is_same(&self, other: &Self) -> bool {
        self.engine == other.engine
            && self.drifts == other.drifts
            && self.not_compared == other.not_compared
            && self.limits == other.limits
    }

    /// The same for the same drift, so a schedule tells of it once.
    pub fn fingerprint(&self) -> String {
        let mut hash = Sha256::new();
        for drift in &self.drifts {
            let object = drift.object();
            let live = drift.live.as_ref();
            let parts: [String; 5] = [
                drift.kind.id().to_string(),
                object.kind.clone(),
                object.full_name(),
                live.map_or(String::new(), |l| comparable_definition(&l.text())),
                drift.detail(),
            ];
            for part in parts {
                hash.update(part.as_bytes());
                hash.update([0]);
            }
        }
        hash.finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect()
    }
}

/// Compare `live` with `baseline`. The baseline's own ignore list applies to
/// both sides.
pub fn compare(baseline: &Baseline, live: &Baseline) -> Result<Comparison, OtherEngine> {
    let same_engine = baseline.engine.connection_kind() == live.engine.connection_kind()
        && Family::of(baseline.engine) == Family::of(live.engine);
    if !same_engine {
        return Err(OtherEngine {
            baseline: baseline.engine.display_name(),
            live: live.engine.display_name(),
        });
    }
    let family = Family::of(live.engine);
    let kinds: BTreeSet<&str> = baseline
        .kinds
        .iter()
        .chain(&live.kinds)
        .map(String::as_str)
        .collect();
    let mut not_compared = Vec::new();
    for kind in &kinds {
        let read = |side: &Baseline| side.kinds.iter().any(|k| k == kind);
        if !read(baseline) {
            not_compared.push((kind.to_string(), reason::baseline_skipped()));
        } else if let Some(why) = baseline.why_unseen(kind) {
            not_compared.push((kind.to_string(), reason::then(reason::known(why))));
        }
        if !read(live) {
            not_compared.push((kind.to_string(), reason::live_skipped()));
        } else if let Some(why) = live.why_unseen(kind) {
            not_compared.push((kind.to_string(), reason::known(why)));
        }
    }
    let mut limits = Vec::new();
    if !live.complete {
        limits.push(reason::known(&live.incomplete_reason));
    }
    if !baseline.complete {
        limits.push(reason::then(reason::known(&baseline.incomplete_reason)));
    }

    let index = |side: &Baseline| -> BTreeMap<[String; 4], BaselineObject> {
        let mut objects: Vec<&BaselineObject> = side
            .objects
            .iter()
            .filter(|o| !baseline.is_ignored(o))
            .collect();
        objects.sort_by_cached_key(|o| o.text());
        let mut out = BTreeMap::new();
        for object in objects {
            let (kind, schema, table, name) = object.key();
            let mut key = [kind, schema, table, name].map(str::to_string);
            // Two constraints without a name may cover the same columns.
            while out.contains_key(&key) {
                key[3].push_str(" (again)");
            }
            out.insert(key, object.clone());
        }
        out
    };
    let (wanted, found) = (index(baseline), index(live));
    if wanted.is_empty() && found.is_empty() {
        limits.push(reason::nothing_compared());
    }
    // MySQL, Oracle and SQLite have no schemas here; all was compared.
    let has_schemas = |side: &Baseline| side.objects.iter().any(|o| !o.schema.is_empty());
    if has_schemas(baseline) || has_schemas(live) {
        let gone: Vec<&str> = empty_schemas(live).collect();
        limits.extend(
            empty_schemas(baseline)
                .filter(|schema| gone.contains(schema))
                .map(reason::empty_schema),
        );
    }
    let mut drifts = Vec::new();
    for (key, object) in &wanted {
        match found.get(key) {
            Some(other) => drifts.extend(changed(family, object, other, live, baseline)),
            None => drifts.push(absent(object, live, true)),
        }
    }
    for (key, object) in &found {
        if !wanted.contains_key(key) {
            drifts.push(absent(object, baseline, false));
        }
    }
    drifts.sort_by(|a, b| {
        (a.kind == DriftKind::Unproven, a.risk.rank())
            .cmp(&(b.kind == DriftKind::Unproven, b.risk.rank()))
            .then_with(|| a.object().full_name().cmp(&b.object().full_name()))
            .then_with(|| a.object().kind.cmp(&b.object().kind))
    });
    Ok(Comparison {
        engine: live.engine,
        baseline_version: baseline.server_version.clone(),
        live_version: live.server_version.clone(),
        compared: wanted.len(),
        drifts,
        not_compared,
        limits,
    })
}

/// `object` is only on one side; `other` is the side that lacks it.
fn absent(object: &BaselineObject, other: &Baseline, in_baseline: bool) -> Drift {
    let proven = other.saw_all(&object.kind);
    // `other` is the baseline when the object is only in the database.
    let known = |text: &str| {
        let why = reason::known(text);
        if in_baseline { why } else { reason::then(why) }
    };
    let reason = if proven {
        DisplayMessage::raw("")
    } else if let Some(why) = other.why_unseen(&object.kind) {
        known(why)
    } else if !other.kinds.contains(&object.kind) {
        reason::kind_skipped(&object.kind)
    } else {
        known(&other.incomplete_reason)
    };
    let kind = match (proven, in_baseline) {
        (false, _) => DriftKind::Unproven,
        (true, true) => DriftKind::Missing,
        (true, false) => DriftKind::Extra,
    };
    let (baseline, live) = if in_baseline {
        (Some(object.clone()), None)
    } else {
        (None, Some(object.clone()))
    };
    let mut drift = Drift {
        kind,
        baseline,
        live,
        columns: Vec::new(),
        reason,
        risk: Risk::Review,
    };
    drift.risk = risk(None, &drift);
    drift
}

/// Whether two definitions differ in white space at most. What stands in
/// quotes has to be the same to the letter.
fn same_text(a: &str, b: &str) -> bool {
    let quoted = |text: &str| -> Vec<String> {
        text.split('\'')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect()
    };
    comparable_definition(a) == comparable_definition(b) && quoted(a) == quoted(b)
}

fn same_column(a: &BaselineColumn, b: &BaselineColumn) -> bool {
    let same_default = match (&a.default, &b.default) {
        (Some(a), Some(b)) => same_text(a, b),
        (a, b) => a == b,
    };
    a.data_type.eq_ignore_ascii_case(&b.data_type)
        && a.nullable == b.nullable
        && same_default
        && comparable_definition(&a.extra).eq_ignore_ascii_case(&comparable_definition(&b.extra))
}

fn changed(
    family: Family,
    wanted: &BaselineObject,
    found: &BaselineObject,
    live: &Baseline,
    baseline: &Baseline,
) -> Option<Drift> {
    let columns = column_changes(wanted, found);
    let definitions = same_text(&wanted.text(), &found.text());
    let mut drift = Drift {
        kind: DriftKind::Changed,
        baseline: Some(wanted.clone()),
        live: Some(found.clone()),
        columns,
        reason: DisplayMessage::raw(""),
        risk: Risk::Review,
    };
    if wanted.unreadable || found.unreadable {
        drift.kind = DriftKind::Unproven;
        drift.reason = if found.unreadable {
            reason::unreadable_now()
        } else {
            reason::unreadable_then()
        };
        return Some(drift);
    }
    if drift.columns.is_empty() && definitions {
        return None;
    }
    // A read that was cut short may have only a part of the definition.
    let cut = live
        .why_unseen(&wanted.kind)
        .map(reason::known)
        .or_else(|| {
            let why = baseline.why_unseen(&wanted.kind)?;
            Some(reason::then(reason::known(why)))
        });
    if let Some(why) = cut {
        drift.kind = DriftKind::Unproven;
        drift.reason = why;
        drift.risk = risk(None, &drift);
        return Some(drift);
    }
    // A login without a right on a column does not see it.
    let hidden = |change: &ColumnChange| {
        change.live.is_none() && !live.complete || change.baseline.is_none() && !baseline.complete
    };
    if definitions && drift.columns.iter().all(hidden) {
        drift.kind = DriftKind::Unproven;
        drift.reason = if live.complete {
            reason::then(reason::known(&baseline.incomplete_reason))
        } else {
            reason::known(&live.incomplete_reason)
        };
    }
    drift.risk = risk(Some(family), &drift);
    Some(drift)
}

fn column_changes(wanted: &BaselineObject, found: &BaselineObject) -> Vec<ColumnChange> {
    let by_name = |object: &BaselineObject| -> BTreeMap<String, BaselineColumn> {
        object
            .columns
            .iter()
            .map(|c| (c.name.clone(), c.clone()))
            .collect()
    };
    let other = by_name(found);
    let mut out: Vec<ColumnChange> = wanted
        .columns
        .iter()
        .filter(|c| !other.get(&c.name).is_some_and(|o| same_column(c, o)))
        .map(|c| ColumnChange {
            baseline: Some(c.clone()),
            live: other.get(&c.name).cloned(),
        })
        .collect();
    let known = by_name(wanted);
    out.extend(
        found
            .columns
            .iter()
            .filter(|c| !known.contains_key(&c.name))
            .map(|c| ColumnChange {
                baseline: None,
                live: Some(c.clone()),
            }),
    );
    out
}

/// How much putting the database back would hurt: the shared triage, made
/// sharper by the columns.
fn risk(family: Option<Family>, drift: &Drift) -> Risk {
    let status = match drift.kind {
        DriftKind::Missing => DifferenceStatus::MissingInTarget,
        DriftKind::Extra => DifferenceStatus::ExtraInTarget,
        DriftKind::Changed => DifferenceStatus::Changed,
        DriftKind::Unproven => DifferenceStatus::ManualReview,
    };
    let object = drift.object();
    let base = base_risk(&ComparedDifference {
        status,
        object: SchemaObject {
            schema: object.schema.clone(),
            name: object.name.clone(),
            kind: object.kind.clone(),
            definition: object.text(),
        },
        target_definition: drift.live.as_ref().map(BaselineObject::text),
        note: String::new(),
    });
    let Some(family) = family.filter(|_| drift.kind == DriftKind::Changed) else {
        return base;
    };
    drift
        .columns
        .iter()
        .map(|change| match (&change.baseline, &change.live) {
            (None, Some(_)) => Risk::DataLoss,
            (Some(_), None) => Risk::Safe,
            (Some(wanted), Some(found)) => match fit(family, &found.data_type, &wanted.data_type) {
                Fit::Narrower => Risk::DataLoss,
                // The same type with another collation sorts and matches
                // differently.
                Fit::Same if !found.data_type.eq_ignore_ascii_case(&wanted.data_type) => {
                    Risk::Review
                }
                Fit::Same if found.nullable == wanted.nullable => Risk::Safe,
                Fit::Same | Fit::Wider if wanted.nullable => Risk::Safe,
                _ => Risk::Review,
            },
            (None, None) => Risk::Review,
        })
        .min()
        .unwrap_or(base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::drift::baseline::Unseen;

    fn column(name: &str, data_type: &str) -> BaselineColumn {
        BaselineColumn {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
            ..BaselineColumn::default()
        }
    }

    fn table(name: &str, columns: Vec<BaselineColumn>) -> BaselineObject {
        BaselineObject {
            kind: "TABLE".into(),
            schema: "public".into(),
            name: name.into(),
            columns,
            ..BaselineObject::default()
        }
    }

    fn schema(objects: Vec<BaselineObject>) -> Baseline {
        Baseline {
            kinds: vec!["TABLE".into(), "VIEW".into()],
            objects,
            ..Baseline::empty(DatabaseType::Postgres)
        }
    }

    fn kinds(comparison: &Comparison) -> Vec<DriftKind> {
        comparison.drifts.iter().map(|d| d.kind).collect()
    }

    #[test]
    fn the_same_schema_is_in_sync_whatever_the_order() {
        let a = schema(vec![table(
            "t",
            vec![column("a", "int"), column("b", "text")],
        )]);
        let b = schema(vec![table(
            "t",
            vec![column("b", "TEXT"), column("a", "int")],
        )]);
        let same = compare(&a, &b).unwrap();
        assert_eq!(same.outcome(), Outcome::InSync);
        assert_eq!(same.compared, 1);
    }

    #[test]
    fn quoted_text_and_twins_without_a_name_are_compared() {
        let object = |kind: &str, name: &str, text: &str| BaselineObject {
            kind: kind.into(),
            name: name.into(),
            definition: vec![text.into()],
            ..BaselineObject::default()
        };
        let view = |text| schema(vec![object("VIEW", "v", text)]);
        let outcome = |a: &Baseline, b: &Baseline| compare(a, b).unwrap().outcome();
        assert_eq!(
            outcome(&view("SELECT  1, 'a b'"), &view("SELECT 1, 'a b'")),
            Outcome::InSync
        );
        assert_eq!(
            outcome(&view("SELECT 1, 'a  b'"), &view("SELECT 1, 'a b'")),
            Outcome::Drifted
        );
        let key = |target: &str| object("VIEW", "([a])", &format!("REFERENCES {target}"));
        let both = schema(vec![key("u"), key("w")]);
        let one = schema(vec![key("w")]);
        assert_eq!(outcome(&both, &one), Outcome::Drifted);
        assert_eq!(outcome(&both, &both), Outcome::InSync);
    }

    #[test]
    fn a_login_that_sees_less_never_reports_a_drop() {
        let wanted = schema(vec![table("t", vec![column("a", "int")])]);
        let mut live = schema(Vec::new());
        assert_eq!(
            kinds(&compare(&wanted, &live).unwrap()),
            [DriftKind::Missing]
        );

        live.complete = false;
        live.incomplete_reason = "no VIEW DEFINITION".into();
        let limited = compare(&wanted, &live).unwrap();
        assert_eq!(kinds(&limited), [DriftKind::Unproven]);
        assert_eq!(limited.outcome(), Outcome::NotProven);
        assert_eq!(limited.drifts[0].detail(), "no VIEW DEFINITION");

        live.complete = true;
        live.unseen = vec![Unseen {
            kind: "TABLE".into(),
            reason: "permission denied".into(),
        }];
        let failed = compare(&wanted, &live).unwrap();
        assert_eq!(kinds(&failed), [DriftKind::Unproven]);
        assert_eq!(failed.not_compared.len(), 1);
    }

    /// The app translates these; a sentence without a key would stay English.
    #[test]
    fn every_reason_of_sqlly_can_be_translated() {
        let mut wanted = schema(vec![table("t", vec![])]);
        let mut live = schema(vec![table("u", vec![])]);
        for side in [&mut wanted, &mut live] {
            side.complete = false;
            side.incomplete_reason = reason::limited(DatabaseType::SqlServer).into_fallback();
        }
        wanted.unseen = vec![Unseen {
            kind: "VIEW".into(),
            reason: reason::too_many_rows("10").into_fallback(),
        }];
        live.kinds.push("TRIGGER".into());
        // As it is after the file was written and read.
        let wanted = Baseline::parse(&wanted.to_text()).unwrap();
        let found = compare(&wanted, &live).unwrap();
        assert_eq!(found.drifts.len(), 2);
        assert!(found.drifts.iter().all(|d| d.reason.key().is_some()));
        assert_eq!((found.not_compared.len(), found.limits.len()), (2, 2));
        let messages = found.not_compared.iter().map(|(_, why)| why);
        for message in messages.chain(&found.limits) {
            assert!(message.key().is_some(), "{message}");
            assert!(
                message.nested_arguments().all(|(_, m)| m.key().is_some()),
                "{message}"
            );
        }
    }

    #[test]
    fn a_limited_baseline_does_not_make_the_database_look_grown() {
        let mut wanted = schema(Vec::new());
        wanted.complete = false;
        let live = schema(vec![table("t", vec![])]);
        assert_eq!(
            kinds(&compare(&wanted, &live).unwrap()),
            [DriftKind::Unproven]
        );
    }

    #[test]
    fn a_limited_login_that_finds_nothing_wrong_has_proved_nothing() {
        let wanted = schema(vec![table("t", vec![])]);
        let mut live = wanted.clone();
        live.complete = false;
        live.incomplete_reason = "limited".into();
        assert_eq!(
            compare(&wanted, &live).unwrap().outcome(),
            Outcome::NotProven
        );
    }

    #[test]
    fn an_unreadable_definition_is_not_a_change() {
        let view = |text: &str, unreadable| BaselineObject {
            kind: "VIEW".into(),
            name: "v".into(),
            definition: vec![text.into()],
            unreadable,
            ..BaselineObject::default()
        };
        let wanted = schema(vec![view("CREATE VIEW v AS SELECT 1", false)]);
        let live = schema(vec![view("", true)]);
        assert_eq!(
            kinds(&compare(&wanted, &live).unwrap()),
            [DriftKind::Unproven]
        );
    }

    #[test]
    fn a_definition_from_a_read_that_was_cut_short_is_not_a_change() {
        let wanted = schema(vec![table(
            "t",
            vec![column("a", "int"), column("b", "int")],
        )]);
        let mut half = schema(vec![table("t", vec![column("a", "int")])]);
        half.unseen = vec![Unseen {
            kind: "TABLE".into(),
            reason: "permission denied".into(),
        }];
        for (baseline, live) in [(&wanted, &half), (&half, &wanted)] {
            let found = compare(baseline, live).unwrap();
            assert_eq!(kinds(&found), [DriftKind::Unproven]);
            assert!(found.drifts[0].detail().contains("permission denied"));
        }
        assert!(compare(&half, &half).unwrap().drifts.is_empty());
    }

    #[test]
    fn a_new_baseline_text_makes_another_comparison() {
        let view = |text: &str| {
            schema(vec![BaselineObject {
                kind: "VIEW".into(),
                name: "v".into(),
                definition: vec![text.into()],
                ..BaselineObject::default()
            }])
        };
        let live = view("SELECT 1");
        let of = |text: &str| compare(&view(text), &live).unwrap();
        assert!(of("SELECT 2").is_same(&of("SELECT 2")));
        assert!(!of("SELECT 2").is_same(&of("SELECT 3")));
    }

    #[test]
    fn columns_say_what_differs_and_how_much_it_hurts() {
        let wanted = schema(vec![table("t", vec![column("a", "varchar(10)")])]);
        let live = schema(vec![table(
            "t",
            vec![column("a", "varchar(50)"), column("b", "int")],
        )]);
        let found = compare(&wanted, &live).unwrap();
        assert_eq!(kinds(&found), [DriftKind::Changed]);
        assert_eq!(found.drifts[0].risk, Risk::DataLoss);
        assert_eq!(
            found.drifts[0].detail(),
            "a: varchar(10) -> varchar(50); b: - -> int"
        );
    }

    #[test]
    fn the_fingerprint_follows_the_drift() {
        let wanted = schema(vec![table("t", vec![column("a", "int")])]);
        let live = |t: &str| schema(vec![table("t", vec![column("a", t)])]);
        let print = |live: &Baseline| compare(&wanted, live).unwrap().fingerprint();
        assert_eq!(print(&live("text")), print(&live("text")));
        assert_ne!(print(&live("text")), print(&live("bigint")));
    }

    #[test]
    fn another_engine_is_refused() {
        let other = Baseline::empty(DatabaseType::CockroachDb);
        assert!(compare(&schema(Vec::new()), &other).is_err());
    }

    #[test]
    fn nothing_compared_is_not_in_sync() {
        let nothing = compare(&schema(Vec::new()), &schema(Vec::new())).unwrap();
        assert_eq!(nothing.compared, 0);
        assert_eq!(nothing.outcome(), Outcome::NotProven);
    }

    #[test]
    fn a_schema_without_objects_on_either_side_is_not_in_sync() {
        let only = |schemas: &[&str]| Baseline {
            schemas: schemas.iter().map(|s| s.to_string()).collect(),
            ..schema(vec![table("t", vec![column("a", "integer")])])
        };
        let found = |schemas: &[&str]| compare(&only(schemas), &only(schemas)).unwrap().outcome();
        assert_eq!(found(&["PUBLIC"]), Outcome::InSync);
        assert_eq!(found(&["public", "slaes"]), Outcome::NotProven);
    }

    #[test]
    fn a_schema_that_was_dropped_is_drift() {
        let baseline = Baseline {
            schemas: vec!["public".into()],
            ..schema(vec![table("t", vec![column("a", "integer")])])
        };
        let live = Baseline {
            objects: Vec::new(),
            ..baseline.clone()
        };
        let found = compare(&baseline, &live).unwrap();
        assert_eq!(kinds(&found), [DriftKind::Missing]);
    }
}
