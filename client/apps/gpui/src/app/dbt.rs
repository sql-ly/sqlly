use super::*;

use crate::dbt_support::{DbtEditorContext, ProjectState};
use std::path::Path;
use std::sync::Arc;

impl AppView {
    // ── dbt projects ───────────────────────────────────────────────────────

    /// Work out which file-backed tabs are dbt models, (re)load the projects
    /// behind them off the UI thread, and hand each editor its context.
    /// Runs when a tab becomes file-backed and on every file-watch tick;
    /// cheap when nothing changed (a map lookup per tab plus a periodic
    /// modification-time check per project).
    pub(super) fn sync_dbt_contexts(&mut self, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let live: Vec<String> = self.tabs.iter().map(|t| t.id.clone()).collect();
            let live_refs: Vec<&str> = live.iter().map(String::as_str).collect();
            self.dbt.retain_tabs(&live_refs);
            let mut roots: Vec<PathBuf> = Vec::new();
            for tab in &self.tabs {
                if let Some(root) = self.dbt.root_for_tab(&tab.id, tab.file_path.as_deref())
                    && !roots.contains(&root)
                {
                    roots.push(root);
                }
            }
            for root in self.dbt.roots_to_load(&roots, std::time::Instant::now()) {
                let load_root = root.clone();
                let task = cx
                    .background_spawn(async move { crate::dbt_support::load_project(&load_root) });
                cx.spawn(async move |this, cx| {
                    let result = task.await;
                    this.update(cx, |this, cx| {
                        if let Err(error) = &result {
                            this.log.log_verbose("dbt", error);
                        }
                        this.dbt.finish_load(&root, result);
                        this.attach_dbt_contexts(cx);
                    })
                    .ok();
                })
                .detach();
            }
            self.attach_dbt_contexts(cx);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    /// Give every tab's editor the context its file calls for, replacing it
    /// only when the project was reloaded or the tab's file changed.
    fn attach_dbt_contexts(&mut self, cx: &mut Context<Self>) {
        for i in 0..self.tabs.len() {
            let tab = &self.tabs[i];
            let file = tab.file_path.clone();
            let root = self.dbt.root_for_tab(&tab.id, file.as_deref());
            let wanted = root.and_then(|root| self.dbt.project(&root));
            let editor = tab.editor.clone();
            let current = editor.read(cx).dbt_context().cloned();
            let up_to_date = match (&current, &wanted, &file) {
                (None, None, _) => true,
                (Some(ctx), Some(project), Some(file)) => {
                    Arc::ptr_eq(&ctx.project, project) && ctx.file == Path::new(file)
                }
                _ => false,
            };
            if up_to_date {
                continue;
            }
            let next = match (wanted, file) {
                (Some(project), Some(file)) => Some(Arc::new(DbtEditorContext::new(
                    project,
                    PathBuf::from(file),
                ))),
                _ => None,
            };
            editor.update(cx, |e, cx| e.set_dbt_context(next, cx));
        }
    }

    /// The active tab's dbt context, or a status message explaining why
    /// there is none.
    fn active_dbt_context(&mut self, cx: &mut Context<Self>) -> Option<Arc<DbtEditorContext>> {
        let tab = self.tabs.get(self.active_tab)?;
        if let Some(ctx) = tab.editor.read(cx).dbt_context().cloned() {
            return Some(ctx);
        }
        let root = self
            .dbt
            .root_for_tab(&tab.id.clone(), tab.file_path.clone().as_deref());
        let (level, message) = match root.as_ref().map(|r| self.dbt.state(r)) {
            Some(ProjectState::Loading) | Some(ProjectState::Loaded) => (
                StatusLevel::Info,
                crate::localization::text("shell.dbt.project_loading"),
            ),
            Some(ProjectState::Failed(error)) => (
                StatusLevel::Error,
                crate::localization::format("shell.dbt.project_load_failed", &[("error", &error)]),
            ),
            Some(ProjectState::Unknown) => (
                StatusLevel::Info,
                crate::localization::text("shell.dbt.project_loading"),
            ),
            None => (
                StatusLevel::Info,
                crate::localization::text("shell.dbt.not_a_model"),
            ),
        };
        if let Some(root) = root {
            self.dbt.retry_failed(&root);
            self.sync_dbt_contexts(cx);
        }
        self.set_status(level, message);
        cx.notify();
        None
    }

    /// Palette "dbt: Open Compiled Model" / "dbt: Run Compiled Model":
    /// render the active model (unsaved edits included) to plain SQL, or
    /// fall back to the last `dbt compile` output, and open it in a new
    /// query tab — running it on the active connection when `run` is set.
    pub(super) fn open_dbt_compiled_model(&mut self, run: bool, cx: &mut Context<Self>) {
        let Some(ctx) = self.active_dbt_context(cx) else {
            return;
        };
        let Some(text) = self
            .tabs
            .get(self.active_tab)
            .map(|tab| tab.editor.read(cx).text().to_string())
        else {
            return;
        };
        let compiled = match sqlly_intel::dbt::compile_model(&ctx.project, &ctx.file, &text) {
            Ok(compiled) => compiled,
            Err(err) => {
                self.set_status(
                    StatusLevel::Error,
                    crate::dbt_support::compile_failure_message(&err),
                );
                cx.notify();
                return;
            }
        };
        let (level, message) = match &compiled {
            sqlly_intel::dbt::CompiledModel::Rendered(_) => (
                StatusLevel::Success,
                crate::localization::format(
                    "shell.dbt.compiled_opened",
                    &[("model", &ctx.model_name())],
                ),
            ),
            sqlly_intel::dbt::CompiledModel::FromDbtCompile { path, .. } => (
                StatusLevel::Warning,
                crate::localization::format(
                    "shell.dbt.used_dbt_compile_output",
                    &[("path", &path.display().to_string())],
                ),
            ),
        };
        self.new_tab(cx, Some(compiled.sql().to_string()));
        self.set_status(level, message);
        if run {
            let tab_idx = self.active_tab;
            self.execute_query(tab_idx, cx);
        }
        cx.notify();
    }

    /// Modifier-click on a `ref('…')` or `source('…')` in a dbt model: open
    /// the model file or the sources file that declares it. Returns false
    /// when the click is not on such a call, leaving the click to the
    /// regular database-object navigation.
    pub(super) fn try_dbt_navigation(
        &mut self,
        tab_idx: usize,
        sql: &str,
        offset: usize,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(ctx) = self
            .tabs
            .get(tab_idx)
            .and_then(|tab| tab.editor.read(cx).dbt_context().cloned())
        else {
            return false;
        };
        let Some(call) = sqlly_intel::dbt::call_at(sql, offset) else {
            return false;
        };
        let definition = call.definition_path(&ctx.project).and_then(|path| {
            let path_str = path.to_string_lossy().to_string();
            if let Some(idx) = self
                .tabs
                .iter()
                .position(|t| t.file_path.as_deref() == Some(path_str.as_str()))
            {
                return Some(Err(idx));
            }
            std::fs::read_to_string(&path)
                .ok()
                .map(|content| Ok((path, content)))
        });
        match definition {
            Some(Err(idx)) => self.select_tab(idx, cx),
            Some(Ok((path, content))) => self.finish_opening_sql_file(path, content, cx),
            None => {
                let name = match &call {
                    sqlly_intel::dbt::DbtCall::Ref { name, .. } => name.clone(),
                    sqlly_intel::dbt::DbtCall::Source { source, table } => {
                        format!("{source}.{table}")
                    }
                };
                self.set_status(
                    StatusLevel::Info,
                    crate::localization::format("shell.dbt.definition_missing", &[("name", &name)]),
                );
            }
        }
        cx.notify();
        true
    }

    /// After File › Open Folder…: say so when the folder is a dbt project.
    pub(super) fn announce_dbt_project_folder(&mut self, folder: &Path) {
        if !folder.join("dbt_project.yml").is_file() {
            return;
        }
        let name = folder
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| folder.display().to_string());
        self.set_status(
            StatusLevel::Info,
            crate::localization::format("shell.dbt.folder_detected", &[("name", &name)]),
        );
    }
}
