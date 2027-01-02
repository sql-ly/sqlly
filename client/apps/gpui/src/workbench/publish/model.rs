//! What the Publish surface works on: a notebook file, its recorded runs and
//! the author's choices. No window here: this runs off the UI thread, and a
//! [`Problem`] is put into words by the surface.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sqlly_core::{ConnectionProfile, DatabaseType, MaskingOverrides};
use sqlly_services::audit_trail::{self, AuditAction, AuditEntry};
use sqlly_services::masking::MaskingRules;
use sqlly_services::notebook::cells::local::targets_local;
use sqlly_services::notebook::run_details::details_of;
use sqlly_services::notebook::run_record::RunRecord;
use sqlly_services::notebook::{
    Cell, CellKind, CellOutput, ConnectionIdentity, Dialects, NotebookDoc, RandomIds,
    ResolvedParams, load,
};
use sqlly_services::notebook_security::scan::scan_notebook_file;
use sqlly_services::publish::build::{BuildError, BuildInput, Published, build, params_of_run};
use sqlly_services::publish::live::{MAX_PACKAGE_BYTES, Package, PackageError};
use sqlly_services::publish::page::render;
use sqlly_services::publish::spec::{columns_used, sidecar, source_of};
use sqlly_services::publish::{Manifest, PublishLabels, PublishSpec, SpecError};
use sqlly_services::report::{RenderOptions, ReportLabels};
use uuid::Uuid;

use crate::notebook::export_dialog::saved_runs;
use crate::notebook::history::store::HistoryStores;

const MAX_NOTEBOOK_BYTES: u64 = 64 * 1024 * 1024;
/// The slot of a cell that names no connection.
const DEFAULT_SLOT: &str = "";
/// How a run records cells that ran in this process, with no profile.
const LOCAL_ENGINE: &str = "DuckDB";

/// A message key and what goes into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub key: &'static str,
    pub arguments: Vec<(&'static str, String)>,
}

impl Problem {
    pub fn new(key: &'static str) -> Self {
        Self {
            key,
            arguments: Vec::new(),
        }
    }

    fn with(key: &'static str, name: &'static str, value: impl ToString) -> Self {
        Self {
            key,
            arguments: vec![(name, value.to_string())],
        }
    }
}

impl From<SpecError> for Problem {
    fn from(error: SpecError) -> Self {
        match error {
            SpecError::Newer => Self::new("workbench.publish.problem_newer"),
            SpecError::Unreadable(why) => {
                Self::with("workbench.publish.problem_settings", "error", why)
            }
            SpecError::Title => Self::new("workbench.publish.problem_title"),
            SpecError::Accent(text) => {
                Self::with("workbench.publish.problem_accent", "colour", text)
            }
            SpecError::Logo => Self::new("workbench.publish.problem_logo"),
            SpecError::Site(site) => Self::with("workbench.publish.problem_site", "site", site),
            SpecError::Rows => Self::with(
                "workbench.publish.problem_rows",
                "most",
                sqlly_services::publish::spec::MAX_ROWS,
            ),
            SpecError::Takeaway => Self::new("workbench.publish.problem_takeaway"),
        }
    }
}

impl From<BuildError> for Problem {
    fn from(error: BuildError) -> Self {
        match error {
            BuildError::Spec(error) => error.into(),
            BuildError::NotebookChanged => Self::new("workbench.publish.problem_changed"),
            BuildError::Nothing => Self::new("workbench.publish.problem_nothing"),
            BuildError::HidesRows(name) => {
                Self::with("workbench.publish.problem_hides_rows", "name", name)
            }
        }
    }
}

impl From<PackageError> for Problem {
    fn from(error: PackageError) -> Self {
        match error {
            PackageError::Spec(error) => error.into(),
            PackageError::Build(error) => error.into(),
            PackageError::NotAPackage | PackageError::Newer => {
                Self::new("workbench.publish.problem_newer")
            }
            PackageError::UnknownParameter(name) => {
                Self::with("workbench.publish.problem_parameter", "name", name)
            }
            PackageError::Writes(count) => {
                Self::with("workbench.publish.problem_writes", "count", count)
            }
        }
    }
}

/// What is masked at this moment. Read again for every preview and every file,
/// since a mask can be added while a notebook is open here.
pub struct Masking {
    pub rules: MaskingRules,
    /// Columns with a Mask format in Settings.
    pub formats: Vec<String>,
    /// The masks of a saved connection.
    pub connection: fn(Uuid) -> Option<MaskingOverrides>,
}

impl Masking {
    /// Reads files: not for the UI thread.
    pub fn now() -> Self {
        let formats = crate::preferences::ResultFormattingPreferences::load();
        let mut names = Vec::new();
        for (name, format) in &formats.column_overrides {
            if format.kind == crate::preferences::ResultKind::Mask {
                names.push(name.clone());
                // `people.card` counts for the column on any table.
                names.extend(name.rsplit_once('.').map(|(_, column)| column.to_string()));
            }
        }
        Self {
            rules: <MaskingRules as crate::preferences::MaskingRulesFile>::load(),
            formats: names,
            connection: |id| crate::connection::ConnectionStore::global().last_masking(id),
        }
    }
}

/// The connection a slot of a run used.
struct Slot {
    /// `None` for the command line's local engine.
    connection: Option<Uuid>,
    /// Its masks when the notebook was opened.
    masking: MaskingOverrides,
}

impl Slot {
    fn masking(&self, now: &Masking) -> MaskingOverrides {
        self.connection
            .and_then(now.connection)
            .unwrap_or_else(|| self.masking.clone())
    }
}

/// A recorded run whose results are still kept.
pub struct Run {
    pub record: RunRecord,
    pub outputs: BTreeMap<String, CellOutput>,
    params: ResolvedParams,
    dialects: Dialects,
    /// Per slot, the connection the run used. A slot that is missing used one
    /// that is no longer saved.
    slots: BTreeMap<String, Slot>,
}

/// An opened notebook.
pub struct Source {
    pub path: PathBuf,
    pub doc: NotebookDoc,
    pub runs: Vec<Run>,
    /// Slot id and label of every connection the cells use.
    pub slots: Vec<(String, String)>,
}

/// The words of a report in the author's language.
#[derive(Clone)]
pub struct Words {
    pub language: String,
    pub labels: PublishLabels,
    pub report_labels: ReportLabels,
    /// The same, by key, for the package.
    pub by_key: BTreeMap<String, String>,
}

/// The slot whose connection `cell` runs on; `None` for a cell that needs no
/// connection.
fn slot_of(doc: &NotebookDoc, cell: &Cell) -> Option<String> {
    (cell.kind == CellKind::Sql && !targets_local(cell)).then(|| {
        doc.effective_connection_ref(cell)
            .unwrap_or(DEFAULT_SLOT)
            .to_string()
    })
}

/// Whether rows recorded under `identity` may be shown now: only while the
/// same connection still signs in as the same person. Rows of a command-line
/// run have no identity and belong to this user's own files.
fn readable(identity: Option<&ConnectionIdentity>, profiles: &[ConnectionProfile]) -> bool {
    let Some(identity) = identity else {
        return true;
    };
    profiles.iter().any(|p| {
        p.id.0.to_string() == identity.profile_id
            && crate::notebook::connection::login_identity(p) == identity.login_identity
    })
}

impl Run {
    fn new(
        doc: &NotebookDoc,
        record: RunRecord,
        outputs: BTreeMap<String, CellOutput>,
        profiles: &[ConnectionProfile],
    ) -> Self {
        let details = details_of(&record);
        let mut slots = BTreeMap::new();
        let mut engines: BTreeMap<String, DatabaseType> = BTreeMap::new();
        for (slot, summary) in &details.connections {
            // The command line's local engine has no connection, so only the
            // general rules mask it.
            if summary.profile_id.is_none() && summary.engine == LOCAL_ENGINE {
                let local = Slot {
                    connection: None,
                    masking: MaskingOverrides::default(),
                };
                slots.insert(slot.clone(), local);
                engines.insert(slot.clone(), DatabaseType::DuckDb);
                continue;
            }
            let profile = profiles
                .iter()
                .find(|p| summary.profile_id.as_deref() == Some(p.id.0.to_string().as_str()));
            if let Some(profile) = profile {
                let used = Slot {
                    connection: Some(profile.id.0),
                    masking: profile.masking.clone(),
                };
                slots.insert(slot.clone(), used);
                engines.insert(slot.clone(), profile.database_type);
            }
        }
        let default = engines
            .get(DEFAULT_SLOT)
            .or_else(|| engines.values().next())
            .copied()
            .unwrap_or(DatabaseType::DuckDb);
        Self {
            params: params_of_run(doc, &details.parameters),
            dialects: Dialects {
                default,
                by_connection_ref: engines
                    .into_iter()
                    .filter(|(slot, _)| !slot.is_empty())
                    .collect(),
            },
            slots,
            record,
            outputs,
        }
    }
}

/// Open `path` with its runs, newest first, and its settings. Reads files and
/// the credential store: not for the UI thread.
pub fn open(path: &Path, profiles: &[ConnectionProfile]) -> Result<(Source, PublishSpec), Problem> {
    open_in(path, profiles, &HistoryStores::open_default())
}

fn open_in(
    path: &Path,
    profiles: &[ConnectionProfile],
    stores: &HistoryStores,
) -> Result<(Source, PublishSpec), Problem> {
    let unreadable = |why: String| Problem::with("workbench.publish.problem_open", "error", why);
    let size = std::fs::metadata(path)
        .map_err(|e| unreadable(e.to_string()))?
        .len();
    if size > MAX_NOTEBOOK_BYTES {
        return Err(Problem::new("workbench.publish.problem_large"));
    }
    let text = std::fs::read_to_string(path).map_err(|e| unreadable(e.to_string()))?;
    if scan_notebook_file(&text).rejected() {
        return Err(Problem::new("workbench.publish.problem_unsafe"));
    }
    let doc = load(Some(&path.to_string_lossy()), &text, &mut RandomIds, None)
        .map_err(|e| unreadable(crate::localization::message(e.message())))?
        .doc;
    let scope = crate::notebook::trust::assess(&doc, Some(path))
        .decision
        .scope;
    let runs: Vec<Run> = scope
        .map(|scope| {
            saved_runs(stores, &scope, &doc.notebook_id, &|_, identity| {
                readable(identity, profiles)
            })
        })
        .unwrap_or_default()
        .into_iter()
        .map(|run| Run::new(&doc, run.record, run.outputs, profiles))
        .collect();
    let settings = sidecar(path);
    let mut spec = match std::fs::read_to_string(&settings) {
        Ok(text) => PublishSpec::from_json(&text)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let none = BTreeMap::new();
            PublishSpec::propose(&doc, runs.first().map_or(&none, |r| &r.outputs))
        }
        Err(e) => {
            return Err(Problem::with(
                "workbench.publish.problem_settings",
                "error",
                e,
            ));
        }
    };
    let mut slots: Vec<(String, String)> = Vec::new();
    for slot in doc.cells.iter().filter_map(|c| slot_of(&doc, c)) {
        if slots.iter().any(|(id, _)| *id == slot) {
            continue;
        }
        let label = doc
            .connection(&slot)
            .map(|c| c.label.clone())
            .unwrap_or_default();
        // The name here is the best guess of the name there.
        if !label.is_empty() {
            spec.server_connections
                .entry(slot.clone())
                .or_insert_with(|| label.clone());
        }
        slots.push((slot, label));
    }
    let source = Source {
        path: path.to_path_buf(),
        doc,
        runs,
        slots,
    };
    Ok((source, spec))
}

impl Source {
    /// Columns the author can list for `cell`, from the results of `run`. A
    /// chart or KPI needs every column it reads, so it has no choice.
    pub fn columns(&self, run: usize, cell: &Cell) -> (Vec<String>, bool) {
        let output = source_of(&self.doc, cell)
            .and_then(|source| self.runs.get(run)?.outputs.get(&source.id));
        if matches!(cell.kind, CellKind::Chart | CellKind::Kpi) {
            return (columns_used(cell, output), false);
        }
        let columns = output.map(|o| o.columns.iter().map(|c| c.name.clone()).collect());
        (columns.unwrap_or_default(), true)
    }

    pub fn publish(
        &self,
        run: usize,
        spec: &PublishSpec,
        words: &Words,
        masking: &Masking,
    ) -> Result<Published, Problem> {
        let run = self
            .runs
            .get(run)
            .ok_or_else(|| Problem::new("workbench.publish.problem_no_run"))?;
        let mut overrides = BTreeMap::new();
        for cell in &self.doc.cells {
            let Some(slot) = slot_of(&self.doc, cell) else {
                continue;
            };
            if !run.outputs.contains_key(&cell.id) {
                continue;
            }
            // Without it nobody knows what that connection masks.
            let used = run
                .slots
                .get(&slot)
                .ok_or_else(|| Problem::new("workbench.publish.problem_connection"))?;
            overrides.insert(cell.id.clone(), used.masking(masking));
        }
        Ok(build(&BuildInput {
            doc: &self.doc,
            outputs: &run.outputs,
            run_doc_hash: &run.record.doc_hash,
            spec,
            dialects: &run.dialects,
            params: &run.params,
            rules: &masking.rules,
            overrides: &overrides,
            masks: &masking.formats,
            labels: &words.labels,
            report_labels: &words.report_labels,
        })?)
    }

    pub fn page(
        &self,
        run: usize,
        spec: &PublishSpec,
        words: &Words,
        masking: &Masking,
    ) -> Result<(Vec<u8>, Manifest), Problem> {
        let report = self.publish(run, spec, words, masking)?;
        let options = RenderOptions {
            labels: words.report_labels.clone(),
            language: words.language.clone(),
            ..RenderOptions::default()
        };
        let html = render(&report, None, &words.labels, &options);
        Ok((html.into_bytes(), report.manifest))
    }

    /// The package for a team server, with the masking of the connections of
    /// `run`.
    pub fn package(
        &self,
        run: usize,
        spec: &PublishSpec,
        words: &Words,
        masking: &Masking,
    ) -> Result<Vec<u8>, Problem> {
        let run = self
            .runs
            .get(run)
            .ok_or_else(|| Problem::new("workbench.publish.problem_no_run"))?;
        for (slot, label) in &self.slots {
            if !run.slots.contains_key(slot) {
                return Err(Problem::new("workbench.publish.problem_connection"));
            }
            let named = spec.server_connections.get(slot);
            if named.is_none_or(|name| name.trim().is_empty()) {
                let label = match label.trim() {
                    "" => crate::localization::text("workbench.publish.default_connection"),
                    label => label.to_string(),
                };
                return Err(Problem::with(
                    "workbench.publish.problem_server_connection",
                    "slot",
                    label,
                ));
            }
        }
        let overrides = run
            .slots
            .iter()
            .map(|(slot, used)| (slot.clone(), used.masking(masking)))
            .collect();
        let formats = masking.formats.clone();
        let package = Package::new(&self.doc, spec, &masking.rules, overrides, formats)?
            .with_language(&words.language, |key| words.by_key.get(key).cloned());
        let bytes = serde_json::to_vec_pretty(&package).map_err(|e| write_problem(&e))?;
        if bytes.len() > MAX_PACKAGE_BYTES {
            return Err(Problem::new("workbench.publish.problem_package_large"));
        }
        Ok(bytes)
    }

    /// Save the choices beside the notebook, where the command line and a job
    /// find them.
    pub fn save_settings(&self, spec: &PublishSpec) -> Result<(), Problem> {
        spec.check()?;
        crate::fs_safe::write_atomic(&sidecar(&self.path), spec.to_json().as_bytes())
            .map_err(|e| write_problem(&e))
    }
}

fn write_problem(error: &dyn std::fmt::Display) -> Problem {
    Problem::with("workbench.publish.problem_write", "error", error)
}

/// Write `bytes` once the audit trail has the record. Without the record
/// there is no file.
pub fn save_file(path: &Path, bytes: &[u8], rows: Option<u64>) -> Result<(), Problem> {
    let entry = AuditEntry {
        at: chrono::Utc::now(),
        action: AuditAction::Export,
        actor: std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "unknown".into()),
        connection_id: None,
        connection_name: None,
        database: None,
        sql_sha256: None,
        sql_redacted: None,
        rows,
        subject: Some(path.display().to_string()),
        reason: None,
    };
    audit_trail::record(entry)
        .map_err(|e| Problem::with("workbench.publish.problem_audit", "error", e))?;
    crate::fs_safe::write_atomic(path, bytes).map_err(|e| write_problem(&e))
}

/// The command a job runs to make the report again.
pub fn refresh_command(cli: &str, notebook: &Path) -> String {
    let quote = crate::cli_command::quote_arg;
    format!(
        "{} publish refresh {} --out {} --yes",
        quote(cli),
        quote(&notebook.to_string_lossy()),
        quote(&notebook.with_extension("html").to_string_lossy())
    )
}

/// Shared by the view and its background work.
pub type SharedSource = Arc<Source>;

#[cfg(test)]
mod tests {
    use super::*;

    fn words() -> Words {
        Words {
            language: "en".into(),
            labels: PublishLabels::default(),
            report_labels: ReportLabels::default(),
            by_key: BTreeMap::new(),
        }
    }

    fn masking() -> Masking {
        Masking {
            rules: MaskingRules::default(),
            formats: vec![],
            connection: |_| None,
        }
    }

    fn notebook(dir: &Path) -> PathBuf {
        let mut doc = NotebookDoc::empty("nb-1", "Sales");
        let mut cell = Cell::new("orders", CellKind::Sql, Default::default());
        cell.source = "SELECT region FROM t".into();
        doc.cells.push(cell);
        let path = dir.join("sales.sqllynb");
        std::fs::write(&path, doc.to_canonical_json()).unwrap();
        path
    }

    fn stores(dir: &Path) -> HistoryStores {
        use sqlly_services::notebook_security::MemoryCacheKey;
        use sqlly_services::notebook_security::cache::MasterKey;
        HistoryStores::open(
            dir.join("data"),
            &MemoryCacheKey::with_key(MasterKey::from_bytes([1; 32])),
        )
    }

    /// `gpui/tests/translation_coverage.rs` relies on this test.
    #[test]
    fn every_problem_has_the_values_its_text_needs() {
        let source = include_str!("model.rs").replace("\r\n", "\n");
        let source = source.split("#[cfg(test)]").next().unwrap();
        let mut seen = 0;
        for (call, has_value) in [("::with(", true), ("::new(", false)] {
            for after in source.split(call).skip(1) {
                let Some(rest) = after.trim_start().strip_prefix('"') else {
                    continue;
                };
                let mut words = rest.split('"').step_by(2);
                let key = words.next().unwrap();
                if !key.starts_with("workbench.publish.problem_") {
                    continue;
                }
                let english = sqlly_i18n::try_text(key).unwrap_or_else(|| panic!("no {key}"));
                let named: Vec<&str> = english
                    .split('{')
                    .skip(1)
                    .filter_map(|part| part.split('}').next())
                    .collect();
                let given: Vec<&str> = if has_value {
                    words.next().into_iter().collect()
                } else {
                    Vec::new()
                };
                assert_eq!(named, given, "{key}");
                seen += 1;
            }
        }
        assert!(seen > 15, "found only {seen} problems");
    }

    #[test]
    fn a_notebook_without_a_run_publishes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = notebook(dir.path());
        let stores = stores(dir.path());
        let (source, mut spec) = open_in(&path, &[], &stores).expect("opens");
        assert!(source.runs.is_empty());
        assert_eq!(spec.title, "Sales");
        let key = |result: Result<(), Problem>| result.unwrap_err().key;
        assert_eq!(
            key(source.page(0, &spec, &words(), &masking()).map(|_| ())),
            "workbench.publish.problem_no_run"
        );
        // The choices are saved beside the notebook and found again.
        spec.title = "Weekly sales".into();
        source.save_settings(&spec).expect("saved");
        let (_, again) = open_in(&path, &[], &stores).expect("opens");
        assert_eq!(again.title, "Weekly sales");
        // Settings that cannot be read are not replaced by a new proposal.
        std::fs::write(sidecar(&path), "{").unwrap();
        let broken = open_in(&path, &[], &stores);
        assert_eq!(
            broken.err().map(|p| p.key),
            Some("workbench.publish.problem_settings")
        );
    }

    #[test]
    fn a_run_on_a_connection_that_is_gone_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = notebook(dir.path());
        let stores = stores(dir.path());
        let (mut source, spec) = open_in(&path, &[], &stores).expect("opens");
        let record: RunRecord = serde_json::from_value(serde_json::json!({
            "run_id": "r1", "notebook_id": "nb-1", "doc_hash": "h",
            "started_at": "2026-01-01T00:00:00Z", "ended_at": null,
            "trigger": "cli", "identity_label": "x", "engine_version": "x", "cells": []
        }))
        .unwrap();
        let output = CellOutput {
            columns: vec![],
            rows: Arc::default(),
            row_count: 0,
            completeness: sqlly_services::notebook::Completeness::Complete,
            elapsed_ms: 0,
            run_id: "r1".into(),
            fingerprint: sqlly_services::notebook::Fingerprint("f".into()),
            provenance: Default::default(),
            freshness: Default::default(),
        };
        let outputs = BTreeMap::from([("orders".to_string(), output)]);
        source.runs = vec![Run::new(&source.doc, record, outputs, &[])];
        assert_eq!(
            source
                .publish(0, &spec, &words(), &masking())
                .err()
                .map(|p| p.key),
            Some("workbench.publish.problem_connection")
        );
    }

    #[test]
    fn a_mask_added_while_the_notebook_is_open_counts() {
        let used = Slot {
            connection: Some(Uuid::nil()),
            masking: MaskingOverrides::default(),
        };
        assert!(used.masking(&masking()).include.is_empty());
        let mut now = masking();
        now.connection = |_| {
            Some(MaskingOverrides {
                include: vec![sqlly_core::MaskRule {
                    pattern: "region".into(),
                    scope: sqlly_core::RuleScope::ColumnName,
                }],
                exclude: vec![],
            })
        };
        assert_eq!(used.masking(&now).include.len(), 1);
    }

    #[test]
    fn rows_of_another_sign_in_are_not_offered() {
        let identity = ConnectionIdentity {
            profile_id: "gone".into(),
            login_identity: "ana".into(),
            ..ConnectionIdentity::default()
        };
        assert!(!readable(Some(&identity), &[]));
        assert!(readable(None, &[]));
    }

    #[test]
    fn the_refresh_command_quotes_its_paths() {
        let command = refresh_command("/opt/sqlly-cli", Path::new("/r/my report.sqllynb"));
        assert_eq!(
            command,
            "/opt/sqlly-cli publish refresh '/r/my report.sqllynb' --out '/r/my report.html' --yes"
        );
    }
}
