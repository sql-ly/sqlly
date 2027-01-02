//! What the author chose to publish, saved as `<notebook>.publish.json`
//! beside the notebook. It names cells and columns and never holds a value,
//! a password or a query.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::trace::{hidden_columns, hides_rows};
use crate::analytics::kpi::ColumnRead;
use crate::masking::same_name;
use crate::notebook::cells::kpi::KpiCellSpec;
use crate::notebook::cells::layout::Logo;
use crate::notebook::{Cell, CellKind, CellOutput, NotebookDoc, ParamType};
use crate::report::from_notebook::chart_spec;

pub const VERSION: u32 = 1;
/// Rows of one result in a report unless the author asks for another number.
pub const DEFAULT_ROWS: usize = 1_000;
/// The most rows of one result a report carries: a browser has to hold them.
pub const MAX_ROWS: usize = 10_000;
/// How long the team server may answer from its last run.
pub const DEFAULT_MAX_AGE: u32 = 300;
const MAX_TEXT: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// The notebook's own order.
    Document,
    /// Pickers, then every KPI, then each result with its takeaway.
    #[default]
    Executive,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Brand {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub logo: Option<Logo>,
    /// `#rrggbb`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind", content = "text")]
pub enum Takeaway {
    /// Computed from the result by fixed rules.
    #[default]
    Auto,
    Off,
    /// Typed by the author.
    Text(String),
}

/// One cell to publish. Columns are listed by name so that one added to the
/// query later stays out until the author adds it here.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CellChoice {
    pub id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub columns: Vec<String>,
    #[serde(default)]
    pub takeaway: Takeaway,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PublishSpec {
    pub version: u32,
    pub title: String,
    pub layout: Layout,
    pub brand: Brand,
    pub cells: Vec<CellChoice>,
    /// Shown columns that get a picker in the file.
    pub filters: Vec<String>,
    /// Notebook parameters a viewer of the live report may change.
    pub parameters: Vec<String>,
    /// Parameters an embedding site must fix with its token, such as the
    /// customer. Without them an embedded report is refused.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub locked_parameters: Vec<String>,
    pub max_rows: usize,
    /// Sites that may embed the live report, as origins.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub embed_sites: Vec<String>,
    /// Notebook connection slot → connection name on the team server.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub server_connections: BTreeMap<String, String>,
    pub max_age_seconds: u32,
}

impl Default for PublishSpec {
    fn default() -> Self {
        Self {
            version: VERSION,
            title: String::new(),
            layout: Layout::default(),
            brand: Brand::default(),
            cells: Vec::new(),
            filters: Vec::new(),
            parameters: Vec::new(),
            locked_parameters: Vec::new(),
            max_rows: DEFAULT_ROWS,
            embed_sites: Vec::new(),
            server_connections: BTreeMap::new(),
            max_age_seconds: DEFAULT_MAX_AGE,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SpecError {
    #[error("the report settings were written by a newer version of SQLly")]
    Newer,
    #[error("the report settings cannot be read: {0}")]
    Unreadable(String),
    #[error("the report needs a title of at most {MAX_TEXT} characters")]
    Title,
    #[error("{0:?} is not a colour like #1f5fbf")]
    Accent(String),
    #[error("the logo is not a PNG or a plain SVG of at most 256 KB")]
    Logo,
    #[error("{0:?} is not a site address like https://app.example.com")]
    Site(String),
    #[error("a report shows between 1 and {MAX_ROWS} rows of a result")]
    Rows,
    #[error("a takeaway can have at most {MAX_TEXT} characters")]
    Takeaway,
}

/// `<notebook file>.publish.json`, beside the notebook.
pub fn sidecar(notebook: &Path) -> PathBuf {
    let mut name = notebook
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".publish.json");
    notebook.with_file_name(name)
}

/// The columns a cell draws or computes from `input`, as its own settings name
/// them. Empty for a table, which draws whatever its input has.
pub fn columns_used(cell: &Cell, input: Option<&CellOutput>) -> Vec<String> {
    match cell.kind {
        CellKind::Chart => chart_spec(cell)
            .map(|s| s.columns().into_iter().map(str::to_string).collect())
            .unwrap_or_default(),
        CellKind::Kpi => {
            let Ok(spec) = KpiCellSpec::parse(&cell.spec) else {
                return Vec::new();
            };
            let mut found: Vec<String> = Vec::new();
            for read in spec.tiles.iter().flat_map(|tile| tile.kpi.columns_read()) {
                let name = match read {
                    ColumnRead::Named(name) => Some(name),
                    ColumnRead::First => input
                        .and_then(|output| output.columns.first())
                        .map(|column| column.name.clone()),
                };
                found.extend(name.filter(|name| !found.contains(name)));
            }
            found
        }
        _ => Vec::new(),
    }
}

/// The cell whose rows `cell` shows: itself, or its input.
pub fn source_of<'a>(doc: &'a NotebookDoc, cell: &'a Cell) -> Option<&'a Cell> {
    match cell.kind {
        CellKind::Sql => Some(cell),
        CellKind::Chart | CellKind::Table | CellKind::Kpi => {
            let token = cell.spec_inputs().into_iter().next()?;
            doc.cell(&token).or_else(|| doc.resolve(&token))
        }
        _ => None,
    }
}

/// Whether `cell` shows only some rows of its result in the notebook, by its
/// own filter or by that of the table it reads.
pub fn shows_part(doc: &NotebookDoc, cell: &Cell) -> bool {
    hides_rows(cell)
        || source_of(doc, cell)
            .is_some_and(|source| source.kind == CellKind::Table && hides_rows(source))
}

/// Whether a report can show this kind of cell.
pub fn can_publish(kind: &CellKind) -> bool {
    matches!(
        kind,
        CellKind::Markdown | CellKind::Sql | CellKind::Chart | CellKind::Table | CellKind::Kpi
    )
}

impl PublishSpec {
    /// A first proposal: every cell that is not collapsed and has a result,
    /// with the columns that result has now. A query whose rows a chart or a
    /// table already shows is left out, so its rows are not there twice. A
    /// table that hides rows cannot be published and is left out too.
    pub fn propose(doc: &NotebookDoc, outputs: &BTreeMap<String, CellOutput>) -> Self {
        let shown_elsewhere: Vec<&str> = doc
            .cells
            .iter()
            .filter(|c| c.kind != CellKind::Sql && !c.collapsed)
            .filter_map(|c| source_of(doc, c).map(|s| s.id.as_str()))
            .collect();
        let cells = doc
            .cells
            .iter()
            .filter(|c| !c.collapsed && can_publish(&c.kind) && !shows_part(doc, c))
            .filter_map(|cell| {
                let mut choice = CellChoice {
                    id: cell.id.clone(),
                    ..CellChoice::default()
                };
                if cell.kind == CellKind::Markdown {
                    return (!cell.source.trim().is_empty()).then_some(choice);
                }
                if cell.kind == CellKind::Sql && shown_elsewhere.contains(&cell.id.as_str()) {
                    return None;
                }
                let output = outputs.get(&source_of(doc, cell)?.id)?;
                if output.columns.is_empty() {
                    return None;
                }
                choice.columns = match cell.kind {
                    CellKind::Chart | CellKind::Kpi => columns_used(cell, Some(output)),
                    _ => {
                        // What the author's own grid hides is not proposed.
                        let hidden = hidden_columns(cell);
                        let names = output.columns.iter().map(|c| c.name.clone());
                        names
                            .filter(|n| !hidden.iter().any(|h| same_name(h, n)))
                            .collect()
                    }
                };
                Some(choice)
            })
            .collect();
        Self {
            title: doc.title.clone(),
            cells,
            ..Self::default()
        }
    }

    /// The first chosen cell that hides rows in the notebook. With one of
    /// these nothing is published: not a preview, a file or a package.
    pub fn hiding_rows<'a>(&self, doc: &'a NotebookDoc) -> Option<&'a Cell> {
        doc.cells.iter().find(|cell| {
            !cell.collapsed
                && self.cells.iter().any(|choice| choice.id == cell.id)
                && shows_part(doc, cell)
        })
    }

    pub fn from_json(text: &str) -> Result<Self, SpecError> {
        let spec: Self =
            serde_json::from_str(text).map_err(|e| SpecError::Unreadable(e.to_string()))?;
        if spec.version > VERSION {
            return Err(SpecError::Newer);
        }
        spec.check()?;
        Ok(spec)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_default() + "\n"
    }

    pub fn check(&self) -> Result<(), SpecError> {
        let title = self.title.trim();
        if title.is_empty() || title.chars().count() > MAX_TEXT {
            return Err(SpecError::Title);
        }
        if let Some(accent) = &self.brand.accent
            && !is_colour(accent)
        {
            return Err(SpecError::Accent(accent.clone()));
        }
        if self
            .brand
            .logo
            .as_ref()
            .is_some_and(|l| l.bytes().is_none())
        {
            return Err(SpecError::Logo);
        }
        if self.max_rows == 0 || self.max_rows > MAX_ROWS {
            return Err(SpecError::Rows);
        }
        for site in &self.embed_sites {
            if !is_site(site) {
                return Err(SpecError::Site(site.clone()));
            }
        }
        let long = |t: &Takeaway| matches!(t, Takeaway::Text(t) if t.chars().count() > MAX_TEXT);
        if self.cells.iter().any(|c| long(&c.takeaway)) {
            return Err(SpecError::Takeaway);
        }
        Ok(())
    }

    /// The parameters a viewer may set: listed by the author, not sensitive,
    /// allowed in links, not fixed by an embedding site, and of a type a page
    /// can offer.
    pub fn open_parameters<'a>(
        &self,
        doc: &'a NotebookDoc,
    ) -> Vec<&'a crate::notebook::ParameterDef> {
        self.parameters
            .iter()
            .filter_map(|name| doc.parameter(name))
            .filter(|def| {
                let locked = |name: &String| name.eq_ignore_ascii_case(&def.name);
                !def.is_redacted()
                    && def.shareable
                    && !self.locked_parameters.iter().any(locked)
                    && !matches!(def.ty, ParamType::SecretRef | ParamType::Unknown(_))
            })
            .collect()
    }
}

pub fn is_colour(text: &str) -> bool {
    text.strip_prefix('#')
        .is_some_and(|hex| hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// An origin that can stand in a `frame-ancestors` list as it is: a scheme, a
/// host and maybe a port. No path, no wildcard, and plain http only for this
/// computer.
pub fn is_site(text: &str) -> bool {
    let (secure, rest) = match (text.strip_prefix("https://"), text.strip_prefix("http://")) {
        (Some(rest), _) => (true, rest),
        (_, Some(rest)) => (false, rest),
        _ => return false,
    };
    let (host, port) = match rest.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (rest, None),
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        });
    host_ok
        && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n > 0))
        && (secure || matches!(host, "localhost" | "127.0.0.1"))
}
