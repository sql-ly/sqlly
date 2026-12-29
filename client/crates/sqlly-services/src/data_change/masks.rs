//! The connection's column masks, applied to what a change shows or writes
//! in the clear. A run itself always works on the real values.

use std::collections::BTreeSet;
use std::path::Path;

use sqlly_core::{
    ConnectionKind, ConnectionProfile, DatabaseType, MaskRule, MaskingOverrides, RuleScope,
};

use super::preview::{Preview, PreviewOptions, preview, spread};
use super::request::address;
use super::store::RunImages;
use super::undo::{undo_preview, undo_script};
use super::{
    Change, ChangeError, ChangeResult, Effect, EffectKind, RequestBody, Source, Target,
    parse_change, refuse,
};
use crate::masking::{
    MaskingRules, Traced, columns_for_ai_from, identifiers, mask_error_values_from, rule_matches,
    same_name, table_column_is_masked,
};

#[derive(Debug, Clone, Default)]
pub struct Masks {
    rules: MaskingRules,
    overrides: MaskingOverrides,
    /// Names a connection error may quote.
    names: String,
    /// What the connection is to, as far as it is known.
    engine: Option<DatabaseType>,
    /// Why the rules are not known. Every value is hidden then.
    unknown: Option<ChangeError>,
}

/// The masking rules saved in `path`. Without the file none were ever saved
/// and the built-in ones count. One that cannot be read is an error: what it
/// hid would show otherwise.
pub fn saved_rules(path: &Path) -> ChangeResult<MaskingRules> {
    let damaged = |detail: String| {
        let file = path.display().to_string();
        refuse(
            "services.data_change.errors.masking_rules_damaged",
            format!(
                "The masking rules in {file} cannot be read, so SQLLY does not know which values to hide: {detail}. Restore the file from a backup, or delete it to start again with the built-in rules"
            ),
        )
        .with_arg("file", file)
        .with_arg("detail", detail)
    };
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(MaskingRules::default());
        }
        Err(error) => return Err(damaged(error.to_string())),
    };
    serde_json::from_slice(&text).map_err(|error| damaged(error.to_string()))
}

/// The error for a damaged file of saved connections: the columns masked on
/// them are not known then.
pub fn connections_damaged(path: &Path, detail: &str) -> ChangeError {
    let file = path.display().to_string();
    refuse(
        "services.data_change.errors.connections_damaged",
        format!(
            "The saved connections in {file} cannot be read, so SQLLY does not know which columns are masked on them: {detail}. Repair the file or restore it from a backup, then start SQLLY again"
        ),
    )
    .with_arg("file", file)
    .with_arg("detail", detail.to_string())
}

/// Why recorded values are not written in the clear.
struct Masked {
    columns: String,
    /// "Never mask" for `columns` would allow it.
    liftable: bool,
}

impl From<MaskingRules> for Masks {
    fn from(rules: MaskingRules) -> Self {
        Self {
            rules,
            ..Self::default()
        }
    }
}

impl Masks {
    pub fn new(rules: MaskingRules, profile: &ConnectionProfile) -> Self {
        Self {
            rules,
            overrides: profile.masking.clone(),
            names: format!(
                "{} {} {}",
                profile.server,
                profile.authentication.username().unwrap_or_default(),
                profile.database.as_deref().unwrap_or_default()
            ),
            engine: Some(profile.database_type),
            unknown: None,
        }
    }

    /// Hides every value, because `why` keeps the rules from being known.
    pub fn everything(why: ChangeError) -> Self {
        Self {
            unknown: Some(why),
            ..Self::default()
        }
    }

    /// The masks for `change`. An undo stays possible without the rules: it
    /// puts recorded values back without showing any.
    pub fn for_change(
        rules: ChangeResult<MaskingRules>,
        change: &Change,
        profile: &ConnectionProfile,
    ) -> ChangeResult<Self> {
        match change {
            Change::Statement { .. } => Ok(Self::new(rules?, profile)),
            Change::Restore { .. } => Ok(Self::for_undo(rules, profile)),
        }
    }

    pub fn for_undo(rules: ChangeResult<MaskingRules>, profile: &ConnectionProfile) -> Self {
        match rules {
            Ok(rules) => Self::new(rules, profile),
            Err(why) => Self::everything(why),
        }
    }

    /// These masks and `columns`, which are masked wherever they are shown.
    pub fn also_hiding(mut self, columns: &[String]) -> Self {
        if columns.is_empty() {
            return self;
        }
        if !self.rules.enabled {
            self.rules = MaskingRules {
                enabled: true,
                patterns: Vec::new(),
            };
            self.overrides = MaskingOverrides::default();
        }
        for column in columns {
            self.overrides
                .exclude
                .retain(|rule| !may_exempt(rule, column));
            self.overrides.include.push(MaskRule {
                pattern: column.clone(),
                scope: RuleScope::ColumnName,
            });
        }
        self
    }

    /// Refuses `change` when the rules are not known, unless it is an undo.
    pub(super) fn check_known(&self, change: &Change) -> ChangeResult<()> {
        match (&self.unknown, change) {
            (Some(why), Change::Statement { .. }) => Err(why.clone()),
            _ => Ok(()),
        }
    }

    /// Refuses a preview that shows a column these masks hide: it was read
    /// before they changed.
    pub fn check_shown(
        &self,
        change: &Change,
        target: &Target,
        effect: &Effect,
    ) -> ChangeResult<()> {
        let hidden = self.hidden_names(change, target, effect);
        let shown: BTreeSet<&str> = effect
            .columns
            .iter()
            .chain(&effect.key_columns)
            .filter(|name| hidden.iter().any(|h| same_name(h, name)))
            .filter(|name| !effect.hidden.iter().any(|h| same_name(h, name)))
            .map(String::as_str)
            .collect();
        if shown.is_empty() {
            return Ok(());
        }
        // Nothing was masked; the rules became unreadable.
        if let Some(why) = &self.unknown {
            return Err(why.clone());
        }
        let columns = shown.into_iter().collect::<Vec<_>>().join(", ");
        Err(refuse(
            "services.data_change.errors.masks_changed",
            format!(
                "Masked since this preview was made: {columns}. Preview the change again, so that its values are left out"
            ),
        )
        .with_arg("columns", columns))
    }

    /// The columns of `effect` that must not show a value: those it left out
    /// already and those these masks cover.
    pub fn hidden_names(&self, change: &Change, target: &Target, effect: &Effect) -> Vec<String> {
        let sources = sources(change, target.engine);
        let mut hidden = effect.hidden.clone();
        hidden.extend(self.hidden(target, effect, sources.as_deref()));
        spread(&mut hidden, sources.as_deref().unwrap_or_default());
        hidden
    }

    fn trace(&self, target: &Target, query: &str) -> Traced {
        let name = [super::statement::TRACED_NAME.to_string()];
        let engine = Some(target.engine);
        columns_for_ai_from(engine, &self.rules, &self.overrides, query, &name)
    }

    /// For a request file read without choosing a connection: the masks of
    /// the saved connections it is for. What only some of them show is hidden.
    pub fn for_target(rules: MaskingRules, saved: &[ConnectionProfile], target: &Target) -> Self {
        let mut fitting = saved
            .iter()
            .filter(|p| p.database_type == target.engine && address(p) == target.address);
        let mut overrides = match fitting.next() {
            Some(first) => first.masking.clone(),
            None => MaskingOverrides::default(),
        };
        for other in fitting {
            overrides.include.extend(other.masking.include.clone());
            overrides
                .exclude
                .retain(|rule| other.masking.exclude.contains(rule));
        }
        Self {
            rules,
            overrides,
            names: String::new(),
            engine: Some(target.engine),
            unknown: None,
        }
    }

    /// For the undo script of a run: the masks of the saved connections it
    /// ran on, and those of the time of the run, which a deleted connection
    /// took with it.
    pub fn for_run(
        rules: MaskingRules,
        saved: &[ConnectionProfile],
        images: &RunImages,
    ) -> ChangeResult<Self> {
        let target = &images.target;
        let masks = Self::for_target(rules, saved, target);
        if images.hidden.is_some() {
            return Ok(masks.remembering(images));
        }
        let listed = saved
            .iter()
            .any(|p| p.database_type == target.engine && address(p) == target.address);
        if listed || !masks.rules.enabled {
            return Ok(masks);
        }
        Err(refuse(
            "services.data_change.errors.run_masks_unknown",
            "The connection of this run is no longer saved, and the run was recorded without its masked columns, so SQLLY does not know which values to hide. Add the connection again with its masks, then get the script. Undo still works",
        ))
    }

    /// These masks and the columns that were masked at the time of the run,
    /// unless "Never mask" was chosen for them since. A record that does not
    /// name them may hold a masked value anywhere.
    fn remembering(&self, images: &RunImages) -> Self {
        let mut masks = self.clone();
        let every = || -> Vec<String> {
            let columns = images.columns.iter().map(|c| c.name.clone());
            columns.chain(images.key_columns.iter().cloned()).collect()
        };
        let hidden = images.hidden.clone().unwrap_or_else(every);
        // A copy is masked for as long as what it was read from is.
        let mut copies: Vec<&String> = Vec::new();
        for name in &hidden {
            let is_kept = |read: &String| {
                !same_name(read, name)
                    && hidden.iter().any(|h| same_name(h, read))
                    && !copies.iter().any(|copy| same_name(copy, read))
            };
            let sources = images.sources.as_deref().unwrap_or_default();
            let mut own = sources.iter().filter(|s| same_name(&s.column, name));
            if own.any(|source| source.reads.iter().any(is_kept)) {
                copies.push(name);
            } else if !self.never_masks(&images.target, name) {
                masks.overrides.include.push(MaskRule {
                    pattern: name.clone(),
                    scope: RuleScope::ColumnName,
                });
            }
        }
        masks
    }

    /// Whether `column` would show even if everything were masked.
    fn never_masks(&self, target: &Target, column: &str) -> bool {
        let everything = MaskRule {
            pattern: "*".into(),
            scope: RuleScope::ColumnName,
        };
        let mut masks = self.clone();
        masks.overrides.include = vec![everything];
        !masks.hides(target, column)
    }

    pub fn hides(&self, target: &Target, column: &str) -> bool {
        if self.unknown.is_some() {
            return true;
        }
        let schema = Some(target.schema.as_str()).filter(|s| !s.is_empty());
        table_column_is_masked(&self.rules, &self.overrides, schema, &target.table, column)
    }

    /// Whether a new value may be a copy of a masked one. `known` are the
    /// columns of the table.
    fn is_copy(&self, target: &Target, known: &[&str], source: &Source) -> bool {
        if self.unknown.is_some() {
            return true;
        }
        // PostgreSQL reads `customers.contact_of` as `contact_of(customers)`.
        let calls = target.engine.connection_kind() == ConnectionKind::PostgresWire
            && source
                .of_row
                .iter()
                .any(|name| !known.iter().any(|column| column.eq_ignore_ascii_case(name)));
        match &source.query {
            _ if calls => self.masks_anything(),
            Some(query) if query.is_empty() => self.masks_anything(),
            Some(query) => {
                let traced = self.trace(target, query);
                // All the names are the table's own, whatever the tracer
                // makes of the comments between them.
                let own = traced
                    .tables
                    .is_some_and(|all| all.iter().all(|(_, t)| same_name(t, &target.table)));
                traced.hidden.contains(&true)
                    || own && source.reads.iter().any(|name| self.hides(target, name))
            }
            None => source.reads.iter().any(|name| self.hides(target, name)),
        }
    }

    /// The columns of `effect` whose values are not shown. A new value from an
    /// unknown source counts as a copy of a masked one.
    fn hidden(&self, target: &Target, effect: &Effect, sources: Option<&[Source]>) -> Vec<String> {
        let mut hidden: Vec<String> = effect
            .columns
            .iter()
            .chain(&effect.key_columns)
            .filter(|column| self.hides(target, column))
            .cloned()
            .collect();
        let known: Vec<&str> = effect
            .columns
            .iter()
            .chain(&effect.key_columns)
            .map(String::as_str)
            .collect();
        match sources {
            Some(sources) => hidden.extend(
                sources
                    .iter()
                    .filter(|source| self.is_copy(target, &known, source))
                    .map(|source| source.column.clone()),
            ),
            None if self.masks_anything() => hidden.extend(effect.changed.iter().cloned()),
            None => {}
        }
        hidden
    }

    #[cfg(test)]
    pub(super) fn copies(
        &self,
        target: &Target,
        known: &[&str],
        sources: &[Source],
    ) -> Vec<String> {
        let copies = sources.iter().filter(|s| self.is_copy(target, known, s));
        copies.map(|s| s.column.clone()).collect()
    }

    #[cfg(test)]
    pub(super) fn include_for_test(&mut self, rule: MaskRule) {
        self.overrides.include.push(rule);
    }

    #[cfg(test)]
    pub(super) fn exclude_for_test(&mut self, column: &str) {
        self.overrides.exclude.push(MaskRule {
            pattern: column.into(),
            scope: RuleScope::ColumnName,
        });
    }

    fn masks_anything(&self) -> bool {
        self.rules.enabled && !(self.rules.patterns.is_empty() && self.overrides.include.is_empty())
    }

    /// Reads the preview, then again without the masked columns if there are
    /// any, so their values never get into the request.
    pub async fn preview(&self, profile: &ConnectionProfile, sql: &str) -> ChangeResult<Preview> {
        let safe = |error| self.error(error, sql, None);
        let first = preview(profile, sql, &PreviewOptions::default())
            .await
            .map_err(safe)?;
        let hidden = self.hidden_in(&first);
        if hidden.is_empty() {
            return Ok(first);
        }
        preview(profile, sql, &PreviewOptions { hidden })
            .await
            .map_err(safe)
    }

    pub async fn undo_preview(
        &self,
        profile: &ConnectionProfile,
        images: &RunImages,
    ) -> ChangeResult<Preview> {
        let masks = self.remembering(images);
        let safe = |error| masks.error(error, "", Some((&images.target, &images.key_columns)));
        let first = undo_preview(profile, images, &PreviewOptions::default())
            .await
            .map_err(safe)?;
        let hidden = masks.hidden_in(&first);
        if hidden.is_empty() {
            return Ok(first);
        }
        undo_preview(profile, images, &PreviewOptions { hidden })
            .await
            .map_err(safe)
    }

    fn hidden_in(&self, found: &Preview) -> Vec<String> {
        let sources = sources(&found.change, found.target.engine);
        self.hidden(&found.target, &found.effect, sources.as_deref())
    }

    /// The undo script, unless it would spell out masked values.
    pub fn undo_script(&self, images: &RunImages) -> ChangeResult<String> {
        if let Some(why) = &self.unknown {
            return Err(why.clone());
        }
        // For an update only the changed columns are in the script.
        let all = || images.columns.iter().map(|c| &c.name);
        let columns: Vec<&String> = match images.kind {
            EffectKind::Update => images.changed.iter().collect(),
            _ => all().collect(),
        };
        let written = columns.into_iter().chain(&images.key_columns);
        let known = all().chain(&images.key_columns).map(String::as_str);
        let Some(Masked {
            columns: masked,
            liftable,
        }) = self.in_the_clear(
            &images.target,
            &known.collect::<Vec<_>>(),
            written,
            &images.changed,
            &images.sources,
        )
        else {
            return undo_script(images);
        };
        if !liftable {
            return Err(refuse(
                "services.data_change.errors.masked_undo_off",
                format!(
                    "May hold a copy of a masked value: {masked}. The script would show the recorded values. Undo puts them back without showing them. If it refuses because a row changed since the run, turn masking off in Settings, get the script, then turn masking on again"
                ),
            )
            .with_arg("columns", masked));
        }
        Err(refuse(
            "services.data_change.errors.masked_undo",
            format!(
                "Masked on this connection: {masked}. The script would show the recorded values. Undo puts them back without showing them. If it refuses because a row changed since the run, choose Never mask on this connection for these columns in a result's column menu, or turn masking off in Settings. Then get the script again"
            ),
        )
        .with_arg("columns", masked))
    }

    /// Refuses to write recorded values to a file anyone can read.
    pub(super) fn check_images(&self, images: &RunImages) -> ChangeResult<()> {
        let written = || {
            let columns = images.columns.iter().map(|c| &c.name);
            columns.chain(&images.key_columns)
        };
        self.check_file(self.in_the_clear(
            &images.target,
            &written().map(String::as_str).collect::<Vec<_>>(),
            written(),
            &images.changed,
            &images.sources,
        ))
    }

    /// The same, for the values a run of `body` would record.
    pub(super) fn check_request(&self, body: &RequestBody) -> ChangeResult<()> {
        let effect = &body.effect;
        let written = || effect.columns.iter().chain(&effect.key_columns);
        self.check_file(self.in_the_clear(
            &body.target,
            &written().map(String::as_str).collect::<Vec<_>>(),
            written(),
            &effect.changed,
            &sources(&body.change, body.target.engine),
        ))
    }

    fn check_file(&self, masked: Option<Masked>) -> ChangeResult<()> {
        if let Some(why) = &self.unknown {
            return Err(why.clone());
        }
        let Some(Masked {
            columns: masked,
            liftable,
        }) = masked
        else {
            return Ok(());
        };
        if !liftable {
            return Err(refuse(
                "services.data_change.errors.masked_undo_file_off",
                format!(
                    "May hold a copy of a masked value: {masked}. An undo file would hold the recorded values in plain text. Run this on a computer with a credential store, which keeps them encrypted, or turn masking off in Settings for this run"
                ),
            )
            .with_arg("columns", masked));
        }
        Err(refuse(
            "services.data_change.errors.masked_undo_file",
            format!(
                "Masked on this connection: {masked}. An undo file would hold the recorded values in plain text. Run this on a computer with a credential store, which keeps them encrypted, or choose Never mask on this connection for these columns"
            ),
        )
        .with_arg("columns", masked))
    }

    /// What keeps the values of `written` from being shown, for a copy the
    /// columns it was read from. `None` when nothing is masked.
    fn in_the_clear<'a>(
        &self,
        target: &Target,
        known: &[&str],
        written: impl Iterator<Item = &'a String>,
        changed: &[String],
        sources: &Option<Vec<Source>>,
    ) -> Option<Masked> {
        let mut names: BTreeSet<String> = written
            .filter(|name| self.hides(target, name))
            .cloned()
            .collect();
        let mut liftable = true;
        match sources {
            Some(sources) => {
                for source in sources {
                    if !self.is_copy(target, known, source) {
                        continue;
                    }
                    let read = self.masked_sources(target, known, source);
                    // Advice that would not help is not given.
                    if self.without(&read).is_copy(target, known, source) {
                        liftable = false;
                        names.insert(source.column.clone());
                    } else {
                        names.extend(read);
                    }
                }
            }
            None if self.masks_anything() => {
                liftable = false;
                names.extend(changed.iter().cloned());
            }
            None => {}
        }
        (!names.is_empty()).then(|| Masked {
            columns: names.into_iter().collect::<Vec<_>>().join(", "),
            liftable,
        })
    }

    /// The masked columns that `source` reads: `email` of the table itself,
    /// `people.email` of another one.
    fn masked_sources(&self, target: &Target, known: &[&str], source: &Source) -> BTreeSet<String> {
        let own = |names: &mut dyn Iterator<Item = &str>| -> BTreeSet<String> {
            let masked = names.filter(|name| self.hides(target, name));
            masked.map(str::to_string).collect()
        };
        let Some(query) = &source.query else {
            return own(&mut source.reads.iter().map(String::as_str));
        };
        let traced = self.trace(target, query);
        let mut found = BTreeSet::new();
        for (schema, table) in traced.tables.unwrap_or_default() {
            let itself = same_name(&table, &target.table);
            for word in identifiers(query) {
                let schema = schema.as_deref();
                if table_column_is_masked(&self.rules, &self.overrides, schema, &table, &word) {
                    found.insert(if itself {
                        word
                    } else {
                        format!("{table}.{word}")
                    });
                }
            }
        }
        if found.is_empty() {
            // The whole row.
            found = own(&mut known.iter().copied());
        }
        found
    }

    /// These masks after "Never mask" was chosen for `columns`.
    fn without(&self, columns: &BTreeSet<String>) -> Self {
        let mut lifted = self.clone();
        let rules = columns.iter().map(|name| MaskRule {
            pattern: name.rsplit('.').next().unwrap_or(name).to_string(),
            scope: RuleScope::ColumnName,
        });
        lifted.overrides.exclude.extend(rules);
        lifted
    }

    /// Blanks what this person's masks cover in a request somebody else
    /// wrote. Only for showing: the signature covers the original.
    pub fn cover(&self, body: &mut RequestBody) {
        let hidden = self.hidden_names(&body.change, &body.target, &body.effect);
        blank(&mut body.effect, &hidden);
    }

    /// `error` without stored values. `sql` is what the reader already knows;
    /// `keys` are the table and key an undo names its rows by.
    pub fn error(
        &self,
        error: ChangeError,
        sql: &str,
        keys: Option<(&Target, &[String])>,
    ) -> ChangeError {
        match error.key() {
            Some("services.data_change.errors.undo_conflict")
                if keys.is_some_and(|(target, keys)| {
                    keys.iter().any(|key| self.hides(target, key))
                }) =>
            {
                let places = error.0.arguments().find(|(name, _)| *name == "places");
                let places = places.map_or(String::new(), |(_, places)| places.to_string());
                refuse(
                    "services.data_change.errors.undo_conflict_masked",
                    format!(
                        "Nothing was undone: some rows changed after the run. Their key is masked, so here is their place among the rows of this change, counted from 1: {places}"
                    ),
                )
                .with_arg("rows", places)
            }
            Some("services.data_change.errors.database") => {
                let detail = error
                    .0
                    .arguments()
                    .find(|(name, _)| *name == "detail")
                    .map(|(_, detail)| detail.to_string())
                    .unwrap_or_default();
                // The table is read whole and its triggers may read others,
                // so any quoted value counts, not only the statement's.
                let known = format!("{sql} {}", self.names);
                let safe =
                    mask_error_values_from(&self.rules, &self.overrides, "*", &known, &detail);
                if safe == detail {
                    return error;
                }
                // Elsewhere a trigger could write a text that looks the same.
                let engine = self.engine.or(keys.map(|(target, _)| target.engine));
                let names = engine
                    .filter(|db| db.connection_kind() == ConnectionKind::Tds)
                    .and_then(|_| names_only(&detail));
                super::database_error(names.unwrap_or(safe))
            }
            _ => error,
        }
    }
}

/// SQL Server's message, where it holds nothing but names. The driver quotes
/// the whole of it, so it would be lost with the values. A message with a
/// value outside of these, or from a trigger, is not told apart.
fn names_only(detail: &str) -> Option<String> {
    let rest = detail.strip_prefix("Query execution error: Token error: '")?;
    let (message, after) = rest.split_once("' on server ")?;
    let (_, code) = after.rsplit_once("(code: ")?;
    let code: u32 = code.split_once(',')?.0.parse().ok()?;
    let message = match code {
        // Rights, NULL, foreign keys and checks, deadlock, lock wait, a
        // transaction that ended in a trigger.
        229 | 515 | 547 | 1205 | 1222 | 3609 => message,
        // A key that is taken. In English the names come first and the value
        // stands in parentheses.
        2601 | 2627
            if message.starts_with("Violation of ")
                || message.starts_with("Cannot insert duplicate key row in object ") =>
        {
            &format!("{}[masked]", message.split_once('(')?.0)
        }
        _ => return None,
    };
    Some(format!("{message} (code: {code})"))
}

/// Whether the exemption `rule` can cover a column called `column`.
fn may_exempt(rule: &MaskRule, column: &str) -> bool {
    if rule.scope == RuleScope::ColumnName {
        return rule_matches(rule, column, None);
    }
    // The column's part starts after some dot (one can also be part of a
    // name) or where a wildcard stands for the dot.
    let pattern = &rule.pattern;
    let starts = pattern.char_indices().filter_map(|(at, c)| match c {
        '.' | '?' => Some(at + 1),
        '*' => Some(at),
        _ => None,
    });
    let covers = |start: usize| {
        let end = MaskRule {
            pattern: pattern[start..].to_string(),
            scope: RuleScope::ColumnName,
        };
        rule_matches(&end, column, None)
    };
    pattern.starts_with('/') || std::iter::once(0).chain(starts).any(covers)
}

fn sources(change: &Change, db: DatabaseType) -> Option<Vec<Source>> {
    match change {
        Change::Statement { sql } => parse_change(db, sql).ok().map(|s| s.sources()),
        Change::Restore { sources, .. } => sources.clone(),
    }
}

fn blank(effect: &mut Effect, hidden: &[String]) {
    let is_hidden = |name: &String| hidden.iter().any(|h| same_name(h, name));
    let clear = |cells: &mut Vec<super::Cell>, names: &[String]| {
        for (cell, _) in cells.iter_mut().zip(names).filter(|(_, n)| is_hidden(n)) {
            *cell = None;
        }
    };
    for row in &mut effect.rows {
        clear(&mut row.key, &effect.key_columns);
        for cells in [&mut row.before, &mut row.after].into_iter().flatten() {
            clear(cells, &effect.columns);
        }
    }
    let names: BTreeSet<String> = effect
        .columns
        .iter()
        .chain(&effect.key_columns)
        .filter(|n| is_hidden(n))
        .cloned()
        .collect();
    effect.hidden = names.into_iter().collect();
}
