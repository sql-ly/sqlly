//! dbt project support in the workbench: which tabs are dbt models, the
//! loaded projects behind them, the editor-side context that turns a
//! model's Jinja into analyzable SQL, `ref('…')` / `source('…')`
//! completions, and the user-facing wording for compile failures.
//!
//! The project parsing, renderer and resolution live in
//! [`sqlly_intel::dbt`]; this module only wires them to tabs and editors.
//! Tabs whose file is not inside a dbt project never get a context, so
//! plain SQL editing never runs any of this.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use sqlly_intel::dbt::{self, DbtProject, JinjaCompletionKind, NodeKind, Relation, RenderError};
use sqlly_intel::intellisense::{CompletionItem, CompletionKind, CompletionSource};

/// How often loaded projects are checked for on-disk changes.
const FINGERPRINT_INTERVAL: Duration = Duration::from_secs(2);

/// What an editor needs to read its buffer as a dbt model.
#[derive(Debug)]
pub struct DbtEditorContext {
    pub project: Arc<DbtProject>,
    pub file: PathBuf,
    /// `{{ this }}` for the file, resolved once when the context is built.
    pub this: Option<Relation>,
}

impl DbtEditorContext {
    pub fn new(project: Arc<DbtProject>, file: PathBuf) -> Self {
        let this = project.this_relation(&file);
        Self {
            project,
            file,
            this,
        }
    }

    /// The buffer with every Jinja tag replaced in place by plain SQL of
    /// the same byte length (see [`dbt::analysis_text`]).
    pub fn analysis_text<'s>(&self, src: &'s str) -> Cow<'s, str> {
        dbt::analysis_text(src, &self.project, self.this.as_ref())
    }

    /// The model's name as dbt knows it (the file stem).
    pub fn model_name(&self) -> String {
        self.file
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    }
}

/// Completion items when the caret is inside `ref('…')` or `source('…')`,
/// with the byte offset they replace from.
pub fn jinja_completions(
    ctx: &DbtEditorContext,
    src: &str,
    cursor: usize,
) -> Option<(Vec<CompletionItem>, usize)> {
    let context = dbt::completion_context(src, cursor)?;
    let prefix = context.prefix.to_lowercase();
    let replace_span = Some((context.replace_start, cursor));
    let rank = |name: &str| -> Option<i32> {
        let lower = name.to_lowercase();
        if lower.starts_with(&prefix) {
            Some(10_000)
        } else if lower.contains(&prefix) {
            Some(5_000)
        } else {
            None
        }
    };
    let item = |name: &str, detail: String, score: i32| CompletionItem {
        label: name.to_string(),
        insert_text: name.to_string(),
        kind: CompletionKind::Table,
        source: CompletionSource::Filesystem,
        score,
        detail,
        replace_span,
    };
    let project = &ctx.project;
    let mut items: Vec<CompletionItem> = match &context.kind {
        JinjaCompletionKind::Model => project
            .ref_names()
            .into_iter()
            .filter_map(|node| {
                let score = rank(&node.name)?;
                let key = match node.kind {
                    NodeKind::Model => "editor.dbt.completion.model_detail",
                    NodeKind::Seed => "editor.dbt.completion.seed_detail",
                    NodeKind::Snapshot => "editor.dbt.completion.snapshot_detail",
                };
                let detail =
                    crate::localization::format(key, &[("relation", &node.relation.render())]);
                Some(item(&node.name, detail, score))
            })
            .collect(),
        JinjaCompletionKind::SourceName => project
            .source_names()
            .into_iter()
            .filter_map(|name| {
                let score = rank(name)?;
                let detail = crate::localization::text("editor.dbt.completion.source_detail");
                Some(item(name, detail, score))
            })
            .collect(),
        JinjaCompletionKind::SourceTable { source } => project
            .source_tables(source)
            .into_iter()
            .filter_map(|table| {
                let score = rank(&table.name)?;
                let detail = crate::localization::format(
                    "editor.dbt.completion.source_table_detail",
                    &[("relation", &table.relation.render())],
                );
                Some(item(&table.name, detail, score))
            })
            .collect(),
    };
    items.sort_by(|a, b| b.score.cmp(&a.score).then(a.label.cmp(&b.label)));
    Some((items, context.replace_start))
}

/// The status-bar message for a model that could not be compiled.
pub fn compile_failure_message(err: &RenderError) -> String {
    use crate::localization::format;
    match err {
        RenderError::Unsupported(construct) => format(
            "shell.dbt.compile_failed_unsupported",
            &[("construct", construct)],
        ),
        RenderError::UnknownRef(name) => {
            format("shell.dbt.compile_failed_unknown_ref", &[("name", name)])
        }
        RenderError::UnknownSource(source, table) => format(
            "shell.dbt.compile_failed_unknown_source",
            &[("source", source), ("table", table)],
        ),
        RenderError::EphemeralRef(name) => {
            format("shell.dbt.compile_failed_ephemeral_ref", &[("name", name)])
        }
        RenderError::MissingVar(name) => {
            format("shell.dbt.compile_failed_missing_var", &[("name", name)])
        }
        RenderError::MissingEnvVar(name) => format(
            "shell.dbt.compile_failed_missing_env_var",
            &[("name", name)],
        ),
        RenderError::Syntax(_) => crate::localization::text("shell.dbt.compile_failed_syntax"),
    }
}

/// Load a project the way the app does: profiles from `$DBT_PROFILES_DIR`
/// or `~/.dbt`, environment variables from the process.
pub fn load_project(root: &Path) -> Result<DbtProject, String> {
    DbtProject::load(root, &dbt::LoadOptions::from_environment())
}

/// Where a project stands in the cache.
#[derive(Debug, Clone)]
pub enum ProjectState {
    Unknown,
    Loading,
    Loaded,
    Failed(String),
}

#[derive(Debug, Default)]
struct CacheEntry {
    project: Option<Arc<DbtProject>>,
    fingerprint: Vec<Option<SystemTime>>,
    loading: bool,
    error: Option<String>,
}

/// Loaded projects keyed by root, plus which root each tab belongs to.
#[derive(Debug, Default)]
pub struct DbtWorkbench {
    projects: HashMap<PathBuf, CacheEntry>,
    /// Tab id → (file path the root was computed for, project root).
    tab_roots: HashMap<String, (Option<String>, Option<PathBuf>)>,
    last_fingerprint_check: Option<Instant>,
}

impl DbtWorkbench {
    /// The project root for a tab's file, recomputed only when the tab's
    /// path changes (a handful of `stat` calls up the folder chain).
    pub fn root_for_tab(&mut self, tab_id: &str, file_path: Option<&str>) -> Option<PathBuf> {
        if let Some((checked, root)) = self.tab_roots.get(tab_id)
            && checked.as_deref() == file_path
        {
            return root.clone();
        }
        let root = file_path.and_then(|p| dbt::find_project_root(Path::new(p)));
        self.tab_roots.insert(
            tab_id.to_string(),
            (file_path.map(str::to_string), root.clone()),
        );
        root
    }

    /// Forget tabs that no longer exist.
    pub fn retain_tabs(&mut self, live: &[&str]) {
        self.tab_roots.retain(|id, _| live.contains(&id.as_str()));
    }

    pub fn state(&self, root: &Path) -> ProjectState {
        match self.projects.get(root) {
            None => ProjectState::Unknown,
            Some(entry) => match (&entry.project, &entry.error, entry.loading) {
                (Some(_), _, _) => ProjectState::Loaded,
                (None, _, true) => ProjectState::Loading,
                (None, Some(error), false) => ProjectState::Failed(error.clone()),
                (None, None, false) => ProjectState::Unknown,
            },
        }
    }

    pub fn project(&self, root: &Path) -> Option<Arc<DbtProject>> {
        self.projects.get(root).and_then(|e| e.project.clone())
    }

    /// Roots that need a (re)load: never loaded, or loaded but changed on
    /// disk (checked at most every [`FINGERPRINT_INTERVAL`]). Returned roots
    /// are marked as loading so a slow load is never started twice.
    pub fn roots_to_load(&mut self, roots: &[PathBuf], now: Instant) -> Vec<PathBuf> {
        let check_fingerprints = self
            .last_fingerprint_check
            .is_none_or(|last| now.duration_since(last) >= FINGERPRINT_INTERVAL);
        if check_fingerprints {
            self.last_fingerprint_check = Some(now);
        }
        let mut out = Vec::new();
        for root in roots {
            let entry = self.projects.entry(root.clone()).or_default();
            if entry.loading {
                continue;
            }
            let stale = match &entry.project {
                None => entry.error.is_none(),
                Some(project) => check_fingerprints && project.fingerprint() != entry.fingerprint,
            };
            if stale {
                entry.loading = true;
                out.push(root.clone());
            }
        }
        out
    }

    /// Record a finished load. A failed reload keeps the last good project.
    pub fn finish_load(&mut self, root: &Path, result: Result<DbtProject, String>) {
        let entry = self.projects.entry(root.to_path_buf()).or_default();
        entry.loading = false;
        match result {
            Ok(project) => {
                entry.fingerprint = project.fingerprint();
                entry.project = Some(Arc::new(project));
                entry.error = None;
            }
            Err(error) => {
                if let Some(project) = &entry.project {
                    // Don't retry a broken file every tick: wait for the
                    // next on-disk change.
                    entry.fingerprint = project.fingerprint();
                }
                entry.error = Some(error);
            }
        }
    }

    /// Drop a failed entry so the next sync tries again (used when the
    /// user explicitly asks for something that needs the project).
    pub fn retry_failed(&mut self, root: &Path) {
        if let Some(entry) = self.projects.get_mut(root)
            && entry.project.is_none()
            && !entry.loading
        {
            entry.error = None;
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::fs;

    fn write(root: &Path, rel: &str, text: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    pub(crate) fn fixture() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("shop");
        write(&root, "dbt_project.yml", "name: shop\nprofile: shop\n");
        write(
            &root,
            "profiles.yml",
            "shop:\n  target: dev\n  outputs:\n    dev:\n      type: postgres\n      schema: analytics\n",
        );
        write(
            &root,
            "models/sources.yml",
            "version: 2\nsources:\n  - name: raw\n    tables:\n      - name: orders\n      - name: order_items\n      - name: customers\n",
        );
        write(
            &root,
            "models/stg_orders.sql",
            "select * from {{ source('raw', 'orders') }}",
        );
        write(
            &root,
            "models/orders.sql",
            "select * from {{ ref('stg_orders') }}",
        );
        write(&root, "seeds/order_status.csv", "id,label\n");
        (dir, root)
    }

    pub(crate) fn context(root: &Path, rel: &str) -> DbtEditorContext {
        let project = Arc::new(load_project(root).expect("loads"));
        DbtEditorContext::new(project, root.join(rel))
    }

    #[test]
    fn ref_completions_rank_prefix_matches_first_and_show_the_relation() {
        let (_dir, root) = fixture();
        let ctx = context(&root, "models/orders.sql");
        let src = "select * from {{ ref('ord";
        let (items, start) = jinja_completions(&ctx, src, src.len()).expect("in ref()");
        assert_eq!(start, src.len() - 3);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["order_status", "orders", "stg_orders"]);
        assert_eq!(items[1].replace_span, Some((start, src.len())));
        assert!(items[1].detail.contains("analytics.orders"));
        assert!(items[0].detail.contains("analytics.order_status"));
    }

    #[test]
    fn source_completions_list_sources_then_their_tables() {
        let (_dir, root) = fixture();
        let ctx = context(&root, "models/orders.sql");
        let src = "from {{ source('";
        let (items, _) = jinja_completions(&ctx, src, src.len()).unwrap();
        assert_eq!(
            items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
            vec!["raw"]
        );
        let src = "from {{ source('raw', 'cust";
        let (items, _) = jinja_completions(&ctx, src, src.len()).unwrap();
        assert_eq!(
            items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
            vec!["customers"]
        );
        assert!(items[0].detail.contains("raw.customers"));
    }

    #[test]
    fn no_jinja_completions_outside_ref_or_source() {
        let (_dir, root) = fixture();
        let ctx = context(&root, "models/orders.sql");
        assert!(jinja_completions(&ctx, "select ord", 10).is_none());
    }

    #[test]
    fn editor_context_resolves_this_and_masks_jinja() {
        let (_dir, root) = fixture();
        let ctx = context(&root, "models/orders.sql");
        assert_eq!(ctx.model_name(), "orders");
        assert_eq!(
            ctx.this.as_ref().map(Relation::render),
            Some("analytics.orders".into())
        );
        let src = "select * from {{ ref('stg_orders') }} o";
        let text = ctx.analysis_text(src);
        assert_eq!(text.len(), src.len());
        assert!(text.starts_with("select * from analytics.stg_orders"));
        assert!(text.ends_with(" o"));
    }

    #[test]
    fn workbench_maps_tabs_to_roots_and_tracks_reloads() {
        let (_dir, root) = fixture();
        let mut bench = DbtWorkbench::default();
        let model = root.join("models/orders.sql").to_string_lossy().to_string();
        assert_eq!(bench.root_for_tab("t1", Some(&model)), Some(root.clone()));
        assert_eq!(bench.root_for_tab("t2", Some("/nowhere/x.sql")), None);
        assert_eq!(bench.root_for_tab("t3", None), None);

        let now = Instant::now();
        assert!(matches!(bench.state(&root), ProjectState::Unknown));
        assert_eq!(
            bench.roots_to_load(std::slice::from_ref(&root), now),
            vec![root.clone()]
        );
        assert!(matches!(bench.state(&root), ProjectState::Loading));
        // Already loading: not handed out twice.
        assert!(
            bench
                .roots_to_load(std::slice::from_ref(&root), now)
                .is_empty()
        );
        bench.finish_load(&root, load_project(&root));
        assert!(matches!(bench.state(&root), ProjectState::Loaded));
        // Unchanged on disk: nothing to reload, even after the interval.
        let later = now + FINGERPRINT_INTERVAL;
        assert!(
            bench
                .roots_to_load(std::slice::from_ref(&root), later)
                .is_empty()
        );

        // A new manifest is picked up on the next fingerprint check.
        write(&root, "target/manifest.json", "{}");
        let later = later + FINGERPRINT_INTERVAL;
        assert_eq!(
            bench.roots_to_load(std::slice::from_ref(&root), later),
            vec![root.clone()]
        );

        bench.retain_tabs(&["t1"]);
        assert_eq!(bench.tab_roots.len(), 1);
    }

    #[test]
    fn failed_loads_are_not_retried_until_asked() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        write(&root, "dbt_project.yml", "version: 2\n");
        let mut bench = DbtWorkbench::default();
        let now = Instant::now();
        assert_eq!(
            bench.roots_to_load(std::slice::from_ref(&root), now).len(),
            1
        );
        bench.finish_load(&root, load_project(&root));
        assert!(matches!(bench.state(&root), ProjectState::Failed(_)));
        assert!(
            bench
                .roots_to_load(std::slice::from_ref(&root), now + FINGERPRINT_INTERVAL)
                .is_empty()
        );
        bench.retry_failed(&root);
        assert_eq!(
            bench
                .roots_to_load(std::slice::from_ref(&root), now + FINGERPRINT_INTERVAL * 2)
                .len(),
            1
        );
    }

    #[test]
    fn every_compile_failure_has_a_message() {
        let _guard = crate::localization::test_language(crate::localization::Language::Spanish);
        let errors = [
            RenderError::Unsupported("dbt_utils.star()".into()),
            RenderError::UnknownRef("x".into()),
            RenderError::UnknownSource("raw".into(), "x".into()),
            RenderError::EphemeralRef("x".into()),
            RenderError::MissingVar("x".into()),
            RenderError::MissingEnvVar("X".into()),
            RenderError::Syntax("unterminated tag".into()),
        ];
        for err in errors {
            let message = compile_failure_message(&err);
            assert!(!message.is_empty());
            assert!(
                !message.contains("shell.dbt"),
                "untranslated key: {message}"
            );
            assert!(!message.contains('{'), "unfilled placeholder: {message}");
        }
    }
}
