//! A report the team server runs again for each viewer.
//!
//! The [`Package`] is for the server alone: it holds the notebook, so it holds
//! SQL. What the server's worker answers with ([`LiveReply`]) is the finished
//! page or a code, never a database's own error text, which can quote the
//! query.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlly_core::{DatabaseType, MaskingOverrides};

use super::build::BuildError;
use super::labels::PublishLabels;
use super::page::{LivePage, Picker, PickerInput};
use super::spec::PublishSpec;
use crate::masking::MaskingRules;
use crate::notebook::params::{AllowedValues, ParamType, ParameterDef, parse_text, validate};
use crate::notebook::{NotebookDoc, ParamValue, ResolvedParams};
use crate::report::ReportLabels;

pub const KIND: &str = "sqlly.report_package";
pub const VERSION: u32 = 1;
/// The largest package a server takes.
pub const MAX_PACKAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_VALUE_CHARS: usize = 4_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Package {
    pub kind: String,
    pub version: u32,
    pub notebook: NotebookDoc,
    pub spec: PublishSpec,
    /// The author's masking, which the server's own is added to.
    pub masking: MaskingRules,
    /// Per connection slot, the author's masking of that connection.
    #[serde(default)]
    pub overrides: BTreeMap<String, MaskingOverrides>,
    /// Columns the author's Settings show masked, by name.
    #[serde(default)]
    pub masks: Vec<String>,
    /// The language of the report, as `lang` in the page.
    #[serde(default)]
    pub language: String,
    /// The page's own words in that language, by catalog key.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// The open parameters, so the server can ask for them before it runs
    /// anything. Made from the notebook; never trusted for a run.
    #[serde(default)]
    pub form: Vec<Picker>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackageError {
    #[error("this is not a SQLly report package")]
    NotAPackage,
    #[error("this package was made by a newer version of SQLly")]
    Newer,
    #[error(transparent)]
    Spec(#[from] super::spec::SpecError),
    #[error("parameter {0:?} is not in the notebook")]
    UnknownParameter(String),
    #[error("the notebook changes data in {0} cell(s), so it cannot be a live report")]
    Writes(usize),
    #[error(transparent)]
    Build(#[from] BuildError),
}

impl Package {
    /// The package for `doc`. Saved connections of this computer, the values of
    /// sensitive parameters and rows kept in the notebook's file stay here.
    pub fn new(
        doc: &NotebookDoc,
        spec: &PublishSpec,
        masking: &MaskingRules,
        overrides: BTreeMap<String, MaskingOverrides>,
        masks: Vec<String>,
    ) -> Result<Self, PackageError> {
        let mut notebook = doc.clone();
        for slot in &mut notebook.connection_refs {
            slot.profile_id = None;
        }
        // A Jupyter notebook that was imported brings its old results along.
        notebook.data_retention.embed_outputs = false;
        for name in ["outputs", "sqlly_origin"] {
            notebook.extra.remove(name);
        }
        for cell in &mut notebook.cells {
            cell.extra.remove("outputs");
        }
        for def in &mut notebook.parameters {
            if def.is_redacted() {
                def.default = None;
                def.presets.clear();
            }
        }
        let package = Self {
            kind: KIND.into(),
            version: VERSION,
            notebook,
            spec: spec.clone(),
            masking: masking.clone(),
            overrides,
            masks,
            language: String::new(),
            labels: BTreeMap::new(),
            form: Vec::new(),
        };
        package.check()?;
        Ok(package.with_form())
    }

    fn with_form(mut self) -> Self {
        let (labels, _) = self.page_labels();
        self.form = self
            .spec
            .open_parameters(&self.notebook)
            .into_iter()
            .map(|def| picker(def, (labels.yes.as_str(), labels.no.as_str())))
            .collect();
        self
    }

    /// The page's words from `lookup`, English where it has none.
    #[must_use]
    pub fn with_language(
        mut self,
        language: &str,
        lookup: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let own = PublishLabels::ALL.iter().map(|(key, _)| *key);
        self.labels = own
            .chain(ReportLabels::KEYS.iter().copied())
            .filter_map(|key| Some((key.to_string(), lookup(key)?)))
            .collect();
        self.language = language.to_string();
        self.with_form()
    }

    pub fn page_labels(&self) -> (PublishLabels, ReportLabels) {
        let find = |key: &str| self.labels.get(key).cloned();
        (PublishLabels::resolve(find), ReportLabels::resolve(find))
    }

    pub fn from_json(text: &str) -> Result<Self, PackageError> {
        let raw: Value = serde_json::from_str(text).map_err(|_| PackageError::NotAPackage)?;
        if raw["kind"] != KIND {
            return Err(PackageError::NotAPackage);
        }
        if raw["version"].as_u64().unwrap_or(0) > u64::from(VERSION) {
            return Err(PackageError::Newer);
        }
        let package: Self = serde_json::from_value(raw).map_err(|_| PackageError::NotAPackage)?;
        package.check()?;
        Ok(package)
    }

    fn check(&self) -> Result<(), PackageError> {
        self.spec.check()?;
        let named = self.spec.parameters.iter();
        for name in named.chain(&self.spec.locked_parameters) {
            if self.notebook.parameter(name).is_none() {
                return Err(PackageError::UnknownParameter(name.clone()));
            }
        }
        let writes = self
            .notebook
            .cells
            .iter()
            .filter(|c| !c.execution_policy.read_only)
            .count();
        if writes > 0 {
            return Err(PackageError::Writes(writes));
        }
        if let Some(cell) = self.spec.hiding_rows(&self.notebook) {
            return Err(BuildError::HidesRows(cell.relation_name().to_string()).into());
        }
        Ok(())
    }
}

/// What the server asks its worker for, on standard input.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveRequest {
    pub package: Package,
    /// What the viewer picked, by parameter name.
    #[serde(default)]
    pub values: BTreeMap<String, Vec<String>>,
    /// What the embedding site's signed token fixed. The viewer never sees
    /// these and cannot change them.
    #[serde(default)]
    pub locked: BTreeMap<String, String>,
    /// The request came with such a token, so every locked parameter must be
    /// in it.
    #[serde(default)]
    pub embedded: bool,
    #[serde(default)]
    pub hidden: Vec<(String, String)>,
    /// The address of the page with the pickers, for a report that is shown
    /// where it may not send a form.
    #[serde(default)]
    pub change: Option<String>,
    /// The most rows of one result, when fewer than the author set.
    #[serde(default)]
    pub max_rows: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum LiveReply {
    Page {
        html: String,
        script_hash: String,
        /// The shown tables; see [`super::page::data`].
        data: Value,
    },
    /// `code` is one of the constants in [`refusal`]; `name` a parameter.
    Refused { code: String, name: Option<String> },
}

pub mod refusal {
    /// A value the viewer picked is not allowed.
    pub const BAD_VALUE: &str = "bad_value";
    /// The embedding site's token lacks a parameter it must fix, or names one
    /// the report does not have.
    pub const NOT_LOCKED: &str = "not_locked";
    /// The package breaks a rule that was made after it, such as a table
    /// that hides rows. Its author has to save a new one.
    pub const PACKAGE: &str = "package";
    /// A data check of the notebook failed, so its numbers are not shown.
    pub const CHECKS: &str = "checks";
    /// A chosen cell has no result, because only the app can run it.
    pub const INCOMPLETE: &str = "incomplete";
    /// The report could not be run.
    pub const FAILED: &str = "failed";
}

/// A statement of the run, for the server's audit log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveStatement {
    /// The name of the cell.
    pub cell: String,
    pub connection: String,
    #[serde(default)]
    pub database: Option<String>,
    pub engine: DatabaseType,
    /// As the notebook has it, with the parameters by name: their values may
    /// be sensitive.
    pub sql: String,
    pub ok: bool,
    #[serde(default)]
    pub rows: Option<u64>,
    #[serde(default)]
    pub elapsed_ms: Option<u64>,
}

/// What the worker writes: its reply, and what it sent to the databases.
/// Statements come along with a refusal too, as they ran all the same.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveAnswer {
    #[serde(flatten)]
    pub reply: LiveReply,
    #[serde(default)]
    pub statements: Vec<LiveStatement>,
}

impl LiveReply {
    pub fn refused(code: &str, name: Option<&str>) -> Self {
        Self::Refused {
            code: code.into(),
            name: name.map(str::to_string),
        }
    }
}

/// The values of a run for `request`, or why it is refused. What is locked
/// wins; a value for a parameter that is not open is refused, not ignored.
pub fn values(request: &LiveRequest) -> Result<BTreeMap<String, ParamValue>, LiveReply> {
    let doc = &request.package.notebook;
    let spec = &request.package.spec;
    let mut out = BTreeMap::new();
    let bad = |code, name: &str| LiveReply::refused(code, Some(name));
    let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
    if request.embedded {
        for name in &spec.locked_parameters {
            if !request.locked.keys().any(|k| same(k, name)) {
                return Err(bad(refusal::NOT_LOCKED, name));
            }
        }
    }
    for (name, text) in &request.locked {
        let def = doc
            .parameter(name)
            .filter(|d| !d.is_redacted())
            .ok_or_else(|| bad(refusal::NOT_LOCKED, name))?;
        // Nothing, or the word for it, could open every customer's rows, and
        // of one name in two spellings nobody knows which one is meant.
        let value = read(def, std::slice::from_ref(text))
            .filter(|value| !is_nothing(value) && !out.contains_key(&def.name))
            .ok_or_else(|| bad(refusal::NOT_LOCKED, name))?;
        out.insert(def.name.clone(), value);
    }
    let open = spec.open_parameters(doc);
    for (name, picked) in &request.values {
        // Left empty: the notebook's own default.
        if picked.iter().all(|t| t.trim().is_empty()) {
            continue;
        }
        let Some(def) = open.iter().find(|d| same(&d.name, name)) else {
            return Err(bad(refusal::BAD_VALUE, name));
        };
        if out.contains_key(&def.name) {
            return Err(bad(refusal::BAD_VALUE, name));
        }
        let value = read(def, picked).ok_or_else(|| bad(refusal::BAD_VALUE, name))?;
        out.insert(def.name.clone(), value);
    }
    Ok(out)
}

fn is_nothing(value: &ParamValue) -> bool {
    match value {
        ParamValue::Null => true,
        ParamValue::Text(text) => text.trim().is_empty(),
        ParamValue::List(items) => items.is_empty() || items.iter().any(is_nothing),
        _ => false,
    }
}

fn read(def: &ParameterDef, picked: &[String]) -> Option<ParamValue> {
    if picked.iter().any(|t| t.chars().count() > MAX_VALUE_CHARS) {
        return None;
    }
    let text = match def.ty {
        ParamType::MultiSelect => serde_json::to_string(picked).ok()?,
        ParamType::DateRange => picked.join(".."),
        _ if picked.len() == 1 => picked[0].clone(),
        _ => return None,
    };
    let value = parse_text(def, &text).ok()?;
    validate(def, &value).ok()?;
    Some(value)
}

fn picker(def: &ParameterDef, words: (&str, &str)) -> Picker {
    let field = |kind: &str| PickerInput::Field(kind.to_string());
    Picker {
        name: def.name.clone(),
        label: if def.label.trim().is_empty() {
            def.name.clone()
        } else {
            def.label.clone()
        },
        input: match (&def.ty, choices(def, words)) {
            (ParamType::MultiSelect, Some(choices)) => PickerInput::Many(choices),
            (_, Some(choices)) => PickerInput::Choice(choices),
            (ParamType::DateRange, None) => PickerInput::Range,
            (ParamType::Date, None) => field("date"),
            (ParamType::Datetime { .. }, None) => field("datetime-local"),
            (ParamType::Integer | ParamType::Decimal | ParamType::Slider { .. }, None) => {
                field("number")
            }
            _ => field("text"),
        },
        values: Vec::new(),
    }
}

/// The pickers of the page: every open parameter that is not fixed. A page
/// that links back to its pickers has none of its own.
pub fn live_page(request: &LiveRequest, params: &ResolvedParams, words: (&str, &str)) -> LivePage {
    if request.change.is_some() {
        return LivePage {
            change: request.change.clone(),
            ..LivePage::default()
        };
    }
    let doc = &request.package.notebook;
    let pickers = request
        .package
        .spec
        .open_parameters(doc)
        .into_iter()
        .filter(|def| {
            !request
                .locked
                .keys()
                .any(|k| k.eq_ignore_ascii_case(&def.name))
        })
        .map(|def| Picker {
            values: params.get(&def.name).map(texts).unwrap_or_default(),
            ..picker(def, words)
        })
        .collect();
    LivePage {
        pickers,
        hidden: request.hidden.clone(),
        change: None,
    }
}

fn texts(value: &ParamValue) -> Vec<String> {
    match value {
        ParamValue::Null => Vec::new(),
        ParamValue::List(items) => items.iter().flat_map(texts).collect(),
        ParamValue::DateRange { start, end } => vec![start.to_string(), end.to_string()],
        ParamValue::DateTime(at) => vec![at.format("%Y-%m-%dT%H:%M:%S").to_string()],
        other => vec![super::build::param_text(other)],
    }
}

fn choices(def: &ParameterDef, (yes, no): (&str, &str)) -> Option<Vec<(String, String)>> {
    let plain = |v: &Value| match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    };
    if def.ty == ParamType::Boolean {
        return Some(vec![
            ("true".into(), yes.to_string()),
            ("false".into(), no.to_string()),
        ]);
    }
    if let ParamType::Identifier { allowlist } = &def.ty {
        return Some(allowlist.iter().map(|n| (n.clone(), n.clone())).collect());
    }
    match &def.allowed_values {
        Some(AllowedValues::Static(values)) if !values.is_empty() => Some(
            values
                .iter()
                .map(|v| {
                    let value = plain(v.get("value").unwrap_or(v));
                    let label = v
                        .get("label")
                        .and_then(Value::as_str)
                        .map_or_else(|| value.clone(), str::to_string);
                    (value, label)
                })
                .collect(),
        ),
        _ => None,
    }
}

/// The rules for a live report: the author's added to the ones every SQLly
/// starts with. The package cannot switch masking off on the server.
pub fn rules(author: &MaskingRules) -> MaskingRules {
    let mut rules = MaskingRules::default();
    if author.enabled {
        for rule in &author.patterns {
            if !rules.patterns.contains(rule) {
                rules.patterns.push(rule.clone());
            }
        }
    }
    rules
}

/// The author's and the server's masking of one connection together: what
/// either masks is masked, and only what both exempt is exempt.
pub fn both(author: Option<&MaskingOverrides>, server: &MaskingOverrides) -> MaskingOverrides {
    let Some(author) = author else {
        return MaskingOverrides {
            include: server.include.clone(),
            exclude: Vec::new(),
        };
    };
    let mut include = author.include.clone();
    for rule in &server.include {
        if !include.contains(rule) {
            include.push(rule.clone());
        }
    }
    MaskingOverrides {
        include,
        exclude: author
            .exclude
            .iter()
            .filter(|rule| server.exclude.contains(rule))
            .cloned()
            .collect(),
    }
}
