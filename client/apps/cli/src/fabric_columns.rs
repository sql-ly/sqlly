//! Column lineage for `sqlly-cli fabric` and the MCP tool: where the
//! definitions come from, and how an answer is written.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;
use sqlly_core::provisioning;
use sqlly_fabric::Inventory;
use sqlly_fabric::column_lineage::export;
use sqlly_fabric::column_lineage::graph::{ColumnGraph, Limits};
use sqlly_fabric::column_lineage::hide::{Excerpt, HideValues};
use sqlly_fabric::column_lineage::impact::{Impact, Sources, impact, sources, target};
use sqlly_fabric::column_lineage::load::Material;
use sqlly_fabric::column_lineage::openlineage;
use sqlly_fabric::column_lineage::sample::{self, sample_material};
use sqlly_fabric::git_diff::read_local_git_folder;
use sqlly_fabric::rest::{FabricClient, FabricTransport, Sleeper};
use sqlly_services::masking::{CodeMasks, MaskRule, MaskingRules};
use sqlly_services::mcp::rules::FileRules;
use sqlly_services::mcp::store_view::StoreView;

/// The largest OpenLineage or SQL file read.
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// What to add to the definitions.
#[derive(Clone, Debug, Default)]
pub struct Extras {
    /// OpenLineage event files.
    pub openlineage: Vec<PathBuf>,
    /// `ID=Item name`.
    pub map: Vec<String>,
    /// `Item name=script.sql`.
    pub sql: Vec<String>,
}

pub fn from_sample() -> Material {
    sample_material(Utc::now())
}

pub fn from_repo(dir: &Path) -> Result<Material, String> {
    let folder = read_local_git_folder(dir)?;
    if folder.items.is_empty() {
        let mut error = format!(
            "no Fabric items (folders with a `.platform` file) in {}",
            dir.display()
        );
        for s in folder.skipped.iter().take(5) {
            error.push_str(&format!("\n  {}: {}", s.path, s.reason));
        }
        return Err(error);
    }
    let name = dir
        .canonicalize()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "Git folder".into());
    Ok(Material::from_git(folder, &name))
}

/// Reads one workspace (by ID or name) or, with `None`, all of them.
pub async fn from_service<T, S>(
    client: &FabricClient<'_, T, S>,
    workspace: Option<&str>,
    max_items: usize,
    on_each: impl FnMut(usize, usize),
) -> Result<Material, String>
where
    T: FabricTransport + ?Sized,
    S: Sleeper + ?Sized,
{
    let now = Utc::now();
    let inventory = match workspace.map(str::trim).filter(|w| !w.is_empty()) {
        None => client
            .load_inventory(now)
            .await
            .map_err(|e| e.to_string())?,
        Some(wanted) => {
            let listed = client.list_workspaces().await.map_err(|e| e.to_string())?;
            let found: Vec<_> = listed
                .items
                .into_iter()
                .filter(|w| {
                    w.id.eq_ignore_ascii_case(wanted) || w.display_name.eq_ignore_ascii_case(wanted)
                })
                .collect();
            let [workspace] = found.as_slice() else {
                return Err(if found.is_empty() {
                    format!("no workspace `{wanted}` is visible to this identity")
                } else {
                    format!(
                        "{} workspaces are named `{wanted}`; pass the ID",
                        found.len()
                    )
                });
            };
            let items = client
                .list_items(&workspace.id)
                .await
                .map_err(|e| e.to_string())?;
            Inventory {
                workspaces: found.clone(),
                items: items.items,
                failed_workspaces: Vec::new(),
                complete: items.complete,
                source: sqlly_fabric::FactSource::FabricRest,
                observed_at: now,
            }
        }
    };
    Ok(Material::from_service(client, &inventory, max_items, on_each).await)
}

fn read_file(path: &Path) -> Result<String, String> {
    let fail = |e: std::io::Error| format!("failed reading {}: {e}", path.display());
    let size = std::fs::metadata(path).map_err(fail)?.len();
    if size > MAX_FILE_BYTES {
        return Err(format!(
            "{} is {size} bytes; the limit is {MAX_FILE_BYTES}",
            path.display()
        ));
    }
    std::fs::read_to_string(path).map_err(fail)
}

pub fn add(material: &mut Material, extras: &Extras) -> Result<(), String> {
    for path in &extras.openlineage {
        let name = path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into(),
        );
        let text = read_file(path)?;
        if openlineage::count_events(&text).0 == 0 {
            return Err(format!("{} holds no OpenLineage events", path.display()));
        }
        material.events.push((name, text));
    }
    for pair in &extras.map {
        let (id, name) = pair
            .split_once('=')
            .ok_or_else(|| format!("--map `{pair}` must be ID=Item name"))?;
        material.map_id(id.trim(), name.trim())?;
    }
    for pair in &extras.sql {
        let (name, path) = pair
            .split_once('=')
            .ok_or_else(|| format!("--sql `{pair}` must be Item name=script.sql"))?;
        material.add_sql(name.trim(), read_file(Path::new(path.trim()))?)?;
    }
    Ok(())
}

/// The app's masking rules, for code quoted in answers and exports.
struct Masks {
    code: CodeMasks,
    /// Why the rules could not be read; every column is masked then.
    unread: Option<String>,
}

impl Masks {
    /// `rules` with those of the connections. Without either, nobody knows
    /// what is private.
    fn new(
        rules: Result<MaskingRules, String>,
        own: impl FnOnce() -> Result<Vec<MaskRule>, String>,
    ) -> Self {
        let read = rules.and_then(|rules| {
            // Masking that is off is off for every connection.
            let own = if rules.enabled { own()? } else { Vec::new() };
            Ok(CodeMasks::new(rules, own))
        });
        match read {
            Ok(code) => Self { code, unread: None },
            Err(why) => Self {
                code: CodeMasks::everything(),
                unread: Some(why),
            },
        }
    }
}

impl HideValues for Masks {
    fn covers(&self, schema: &str, table: &str, column: &str) -> bool {
        self.code.covers(schema, table, column)
    }

    fn touches(&self, text: &str) -> bool {
        self.code.touches(text)
    }

    fn excerpt(&self, e: &Excerpt<'_>) -> String {
        if e.comment {
            self.code.comment(e.text, e.covered)
        } else {
            self.code.code(e.text, e.covered, e.words, e.is_name)
        }
    }

    fn secrets(&self, text: &str) -> String {
        self.code.secrets(text)
    }

    fn unreadable(&self) -> Option<&str> {
        self.unread.as_deref()
    }
}

/// The global rules and those of every saved or provisioned connection.
fn masks() -> Masks {
    let saved = std::env::var_os("SQLLY_CONNECTIONS_FILE")
        .filter(|path| !path.is_empty())
        .map_or_else(StoreView::default_path, PathBuf::from);
    let provisioned = provisioning::load_provisioned_connections(
        dirs::config_dir().map(|dir| dir.join("SQLLY").join(provisioning::PROVISIONED_FILE_NAME)),
    );
    Masks::new(FileRules::read_masking(), || {
        // A connection that was skipped may have had rules.
        if let Some(why) = provisioned.not_loaded.first() {
            return Err(why.clone());
        }
        let mut own = connection_rules(&saved)?;
        let profiles = provisioned.profiles().into_iter();
        own.extend(profiles.flat_map(|p| p.masking.include));
        Ok(own)
    })
}

/// The columns that the connections saved in `path` mask besides the global
/// rules.
fn connection_rules(path: &Path) -> Result<Vec<MaskRule>, String> {
    let fail = |e: String| format!("the saved connections cannot be read: {e}");
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(fail(e.to_string())),
    };
    let profiles = StoreView::parse(&text).map_err(fail)?.profiles;
    Ok(profiles
        .into_iter()
        .flat_map(|p| p.masking.include)
        .collect())
}

/// Builds the graph, without the values the masking rules hide. `cancelled` is
/// asked while it is built.
pub fn graph(
    material: &Material,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<ColumnGraph, String> {
    let mut graph = material
        .build(Limits::default(), cancelled, &mut |_, _| {})
        .ok_or_else(|| "reading the definitions was stopped".to_string())?;
    if !graph.hide_values(Arc::new(masks()), cancelled) {
        return Err("hiding masked values was stopped".into());
    }
    Ok(graph)
}

/// One answer per column asked about.
pub enum Answer {
    Impact(Vec<Impact>),
    Sources(Vec<Sources>),
}

pub fn ask(
    g: &ColumnGraph,
    table: &str,
    columns: &[String],
    upstream: bool,
) -> Result<Answer, String> {
    let targets = columns
        .iter()
        .map(|c| target(g, table, c).map_err(|e| e.to_string()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(if upstream {
        Answer::Sources(targets.iter().map(|t| sources(g, t)).collect())
    } else {
        Answer::Impact(targets.iter().map(|t| impact(g, t)).collect())
    })
}

fn join_json(mut all: Vec<serde_json::Value>) -> String {
    let value = if all.len() == 1 {
        all.remove(0)
    } else {
        serde_json::Value::Array(all)
    };
    format!("{value:#}")
}

/// The same header once, then every answer's rows.
fn join_csv(all: Vec<String>) -> String {
    let mut out = String::new();
    for (i, csv) in all.iter().enumerate() {
        let rows = if i == 0 {
            csv.as_str()
        } else {
            csv.split_once('\n').map_or("", |(_, rest)| rest)
        };
        out.push_str(rows);
    }
    out
}

impl Answer {
    pub fn json(&self) -> String {
        join_json(match self {
            Answer::Impact(all) => all.iter().map(export::impact_json).collect(),
            Answer::Sources(all) => all.iter().map(export::sources_json).collect(),
        })
    }

    pub fn csv(&self) -> String {
        join_csv(match self {
            Answer::Impact(all) => all.iter().map(export::impact_csv).collect(),
            Answer::Sources(all) => all.iter().map(export::sources_csv).collect(),
        })
    }

    pub fn markdown(&self) -> String {
        match self {
            Answer::Impact(all) => all.iter().map(export::impact_markdown).collect::<Vec<_>>(),
            Answer::Sources(all) => all.iter().map(export::sources_markdown).collect(),
        }
        .join("\n")
    }

    /// Something was found that depends on a column.
    pub fn found_impact(&self) -> bool {
        matches!(self, Answer::Impact(all) if all.iter().any(|i| !i.hits.is_empty()))
    }

    /// Part of the picture is missing: code was not followed, a link is only
    /// a name match, an item was not read, or a table of unknown make has a
    /// column of this name.
    pub fn has_unknowns(&self) -> bool {
        type Coverage = sqlly_fabric::column_lineage::impact::Coverage;
        let gap = |open: usize, possible: usize, c: &Coverage| {
            open + possible + c.unknowns + c.not_read.len() > 0 || c.truncated
        };
        match self {
            Answer::Impact(all) => all.iter().any(|i| {
                gap(
                    i.open.len() + i.elsewhere.len(),
                    i.possible.len(),
                    &i.coverage,
                )
            }),
            Answer::Sources(all) => all
                .iter()
                .any(|s| gap(s.open.len(), s.possible.len(), &s.coverage)),
        }
    }

    /// Columns no catalog lists and nothing that was read names: most likely
    /// misspelled, so "nothing depends on it" says nothing.
    pub fn unnamed(&self) -> Vec<&str> {
        match self {
            Answer::Impact(all) => all
                .iter()
                .filter(|i| !i.named)
                .map(|i| i.column.as_str())
                .collect(),
            Answer::Sources(all) => all
                .iter()
                .filter(|s| !s.named)
                .map(|s| s.column.as_str())
                .collect(),
        }
    }
}

/// The table and column the sample opens with.
pub fn sample_question() -> (String, Vec<String>) {
    (sample::TABLE.into(), vec![sample::COLUMN.into()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_services::masking::RuleScope;

    #[test]
    fn rules_of_connections_count_and_an_unreadable_file_hides_everything() {
        let dir = tempfile::tempdir().expect("folder");
        let path = dir.path().join("connections.json");
        assert_eq!(connection_rules(&path), Ok(Vec::new()));

        let secret = sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::InMemory,
            key: String::new(),
        };
        let mut profile = sqlly_core::ConnectionProfile::sql_login("Wh", "host", "user", secret);
        profile.masking.include.push(MaskRule {
            pattern: "nickname".into(),
            scope: RuleScope::ColumnName,
        });
        let saved = serde_json::json!({ "version": 1, "profiles": [profile] });
        std::fs::write(&path, saved.to_string()).expect("written");
        let masks =
            |path: &Path| Masks::new(Ok(MaskingRules::default()), || connection_rules(path));
        assert!(masks(&path).covers("dbo", "people", "NickName"));
        assert!(!masks(&path).covers("dbo", "people", "region"));
        assert_eq!(masks(&path).unreadable(), None);

        std::fs::write(&path, "{ not json").expect("written");
        assert!(masks(&path).covers("dbo", "people", "region"));
        assert!(masks(&path).unreadable().is_some());

        // Masking that is off needs no connections.
        let off = MaskingRules {
            enabled: false,
            ..MaskingRules::default()
        };
        let off = Masks::new(Ok(off), || connection_rules(&path));
        assert!(!off.covers("dbo", "people", "ssn"));
    }

    #[test]
    fn damaged_masking_rules_hide_everything_and_say_why() {
        let masks = Masks::new(Err("masking-rules.json is damaged: x".into()), || {
            Ok(Vec::new())
        });
        let mut g = from_sample()
            .build(Limits::default(), &|| false, &mut |_, _| {})
            .expect("built");
        assert!(g.hide_values(Arc::new(masks), &|| false));
        let (table, columns) = sample_question();
        for upstream in [false, true] {
            let answer = ask(&g, &table, &columns, upstream).expect("an answer");
            assert!(answer.json().contains("masking-rules.json is damaged"));
            assert!(answer.markdown().contains("masking-rules.json is damaged"));
        }
        assert!(export::graph_json(&g)["masking_note"].is_string());
        let shown = g.line_to_show(0, 1, "a = 'West'");
        assert!(shown.contains("[masked]") && !shown.contains("West"));
    }
}
