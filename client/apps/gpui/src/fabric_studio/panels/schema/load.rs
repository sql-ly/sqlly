//! What the Schema section does: reading catalogs one query at a time,
//! counting bad rows, keeping descriptions, and handing scripts over.

use std::path::PathBuf;

use sqlly_fabric::schema::catalog::{CATALOG_ROW_CAP, Table};
use sqlly_fabric::schema::checks::{outcome, plan};
use sqlly_fabric::schema::migrate::analyze;
use sqlly_fabric::schema::movement::export_script;
use sqlly_fabric::schema::parse::decode_script;
use sqlly_fabric::schema::script::{data_query, may_be_cut};
use sqlly_fabric::schema::{project, samples};
use sqlly_intel::fabric_tsql::{FabricSqlMode, lint_fabric_tsql};

use super::view::note_paths;
use super::*;

/// The cells of a result as text, the way the core reads them.
fn cells(set: &crate::tool_dialog::ToolQuerySet) -> Vec<Vec<Option<String>>> {
    use sqlly_core::CellValue;
    set.rows
        .iter()
        .map(|row| {
            row.iter()
                .map(|cell| match cell {
                    CellValue::Null => None,
                    CellValue::Bool(b) => Some(if *b { "1" } else { "0" }.to_string()),
                    CellValue::I64(n) => Some(n.to_string()),
                    CellValue::F64(n) => Some(n.to_string()),
                    CellValue::String(text) => Some(text.clone()),
                    // Binary columns are asked for as text, so none come back.
                    CellValue::Bytes(_) => Some(String::new()),
                })
                .collect()
        })
        .collect()
}

/// Line and reason of everything a warehouse does not take in `sql`.
fn lint(sql: &str) -> Vec<(usize, String)> {
    lint_fabric_tsql(sql, FabricSqlMode::Warehouse)
        .into_iter()
        .map(|d| (d.line, d.message))
        .collect()
}

/// The columns of `table` that the user's masks hide in the results of `sql`.
fn masked_columns(
    table: &Table,
    sql: &str,
    profile: &sqlly_core::ConnectionProfile,
) -> Vec<String> {
    let columns: Vec<sqlly_core::ResultColumn> = table
        .columns
        .iter()
        .map(|c| sqlly_core::ResultColumn {
            name: c.name.clone(),
            data_type: c.ty.render(),
            nullable: c.nullable,
        })
        .collect();
    let mut masked = crate::tool_dialog::masked_in_results_of(&columns, sql, profile);
    masked.sort_unstable();
    masked.dedup();
    masked
        .into_iter()
        .map(|ix| columns[ix].name.clone())
        .collect()
}

impl FabricStudioView {
    fn schema_sample(&self) -> bool {
        matches!(self.state.mode, Mode::Sample)
    }

    pub(super) fn pick_schema_item(
        &mut self,
        side: Side,
        row: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(key) = row.and_then(|ix| self.panels.schema.items.get(ix)).cloned() else {
            return;
        };
        if side == Side::Source {
            self.commit_schema_note(cx);
            self.panels.schema.object = None;
            self.panels
                .schema
                .note_input
                .clone()
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.load_schema_notes();
        }
        self.read_schema(side, key, cx);
    }

    /// Reads the catalog of `key` from the start.
    fn read_schema(&mut self, side: Side, key: ResourceKey, cx: &mut Context<Self>) {
        let sample = self.schema_sample();
        let panel = &mut self.panels.schema;
        // An answer still on its way for this side no longer matches a
        // request and is dropped; the other side's read goes on.
        panel.current.take_if(|(_, step)| step.side() == side);
        panel.queue.retain(|step| step.side() != side);
        panel.message = None;
        panel.objects_dirty = true;
        panel.rev += 1;
        if side == Side::Source {
            panel.rows.clear();
            panel.checks = CheckPlan::default();
            panel.outcomes.clear();
        }
        if sample {
            let catalog = match side {
                Side::Source => samples::dev(),
                Side::Target => samples::test(),
            };
            *panel.side_mut(side) = Some(Reading {
                key,
                conn: None,
                catalog,
                status: Status::Ready(Utc::now()),
            });
            panel.catalog_read(side);
            cx.notify();
            return;
        }
        self.run_next_schema_step(cx);
        let panel = &mut self.panels.schema;
        *panel.side_mut(side) = Some(Reading {
            key: key.clone(),
            conn: None,
            catalog: Catalog::default(),
            status: Status::Connecting,
        });
        cx.notify();
        let asked = key.clone();
        self.resolve_endpoint_connection(key, cx, move |this, result, cx| {
            let panel = &mut this.panels.schema;
            let Some(reading) = panel
                .side_mut(side)
                .as_mut()
                .filter(|r| r.key == asked && r.status == Status::Connecting)
            else {
                return;
            };
            match result {
                Ok(conn) => {
                    reading.conn = Some(conn);
                    reading.status = Status::Reading;
                    panel
                        .queue
                        .extend(CatalogPart::ALL.iter().map(|part| Step::Part(side, *part)));
                    panel.steps = panel.queue.len() + usize::from(panel.busy());
                    this.run_next_schema_step(cx);
                }
                Err(load) => {
                    reading.status = Status::Failed(endpoint::unavailable_text(&load));
                    panel.rev += 1;
                }
            }
            cx.notify();
        });
    }

    /// Sends the next query, unless one is running.
    fn run_next_schema_step(&mut self, cx: &mut Context<Self>) {
        loop {
            let panel = &mut self.panels.schema;
            if panel.busy() {
                return;
            }
            let Some(step) = panel.queue.pop_front() else {
                return;
            };
            let source = panel.side(step.side());
            let Some(conn) = source.and_then(|r| r.conn.clone()) else {
                continue;
            };
            let sql_and_cap = match step {
                Step::Part(_, part) => Some((part.sql(), CATALOG_ROW_CAP)),
                Step::Rows(ix) => source
                    .and_then(|r| r.catalog.tables.get(ix))
                    .map(|table| (data_query(table, DATA_ROWS), DATA_ROWS + 1)),
                Step::Check(ix) => panel
                    .checks
                    .checks
                    .get(ix)
                    .map(|c| (c.count_sql.clone(), 1)),
            };
            let Some((sql, row_cap)) = sql_and_cap else {
                continue;
            };
            // A script holds real values, so a table with masked columns is
            // not even read. Rows without those columns would look complete.
            if let Step::Rows(ix) = step
                && let Some(table) = panel.source.as_ref().and_then(|r| r.catalog.tables.get(ix))
            {
                let profile = endpoint::panel_query_profile(
                    &crate::connection::ConnectionStore::global().list(),
                    &conn,
                );
                let masked = masked_columns(table, &sql, &profile);
                if !masked.is_empty() {
                    let entry = TableRows {
                        schema: table.schema.clone(),
                        table: table.name.clone(),
                        error: Some(format!(
                            "your masking rules hide these columns: {}",
                            masked.join(", ")
                        )),
                        ..TableRows::default()
                    };
                    panel.rows.push(entry);
                    panel.rev += 1;
                    continue;
                }
            }
            panel.next_request += 1;
            let request = panel.next_request;
            panel.current = Some((request, step));
            cx.emit(FabricStudioEvent::RunPanelQuery {
                section: Section::Schema,
                request,
                generation: self.generation,
                conn,
                sql,
                row_cap,
            });
            return;
        }
    }

    pub(in crate::fabric_studio) fn apply_schema_query(
        &mut self,
        request: u64,
        result: PanelQueryResult,
        cx: &mut Context<Self>,
    ) {
        let panel = &mut self.panels.schema;
        let Some((_, step)) = panel.current.take_if(|(current, _)| *current == request) else {
            return;
        };
        panel.rev += 1;
        let result = result.map(|set| cells(&set));
        match step {
            Step::Part(side, part) => {
                let refused = match &result {
                    // Without the tables and columns there is nothing to add
                    // keys or code to.
                    Err(error) if part == CatalogPart::Columns => Some(error.clone()),
                    _ => None,
                };
                if let Some(error) = refused {
                    panel.queue.retain(|step| step.side() != side);
                    if let Some(reading) = panel.side_mut(side) {
                        reading.status = Status::Failed(error);
                    }
                } else {
                    if let Some(reading) = panel.side_mut(side) {
                        reading.catalog.apply(part, result);
                    }
                    if !panel
                        .queue
                        .iter()
                        .any(|step| matches!(step, Step::Part(s, _) if *s == side))
                    {
                        if let Some(reading) = panel.side_mut(side) {
                            reading.status = Status::Ready(Utc::now());
                        }
                        panel.catalog_read(side);
                    }
                }
            }
            Step::Rows(ix) => {
                let table = panel
                    .source
                    .as_ref()
                    .and_then(|r| r.catalog.tables.get(ix))
                    .map(|t| (t.schema.clone(), t.name.clone()));
                if let Some((schema, table)) = table {
                    let (mut rows, mut error) = match result {
                        Ok(rows) => (rows, None),
                        Err(error) => (Vec::new(), Some(error)),
                    };
                    let cut_off = rows.len() > DATA_ROWS;
                    rows.truncate(DATA_ROWS);
                    if rows.iter().flatten().flatten().any(|cell| may_be_cut(cell)) {
                        rows.clear();
                        error = Some("a value is longer than 8 KB, too long to script".into());
                    }
                    panel.rows.push(TableRows {
                        schema,
                        table,
                        rows,
                        cut_off,
                        error,
                    });
                }
            }
            Step::Check(ix) => {
                if let Some(slot) = panel.outcomes.get_mut(ix) {
                    *slot = outcome(
                        result.map(|rows| rows.into_iter().next()?.into_iter().next().flatten()),
                    );
                }
            }
        }
        self.run_next_schema_step(cx);
        cx.notify();
    }

    pub(in crate::fabric_studio) fn reload_schema(&mut self, cx: &mut Context<Self>) {
        let target = (self.panels.schema.view == View::Compare)
            .then(|| self.panels.schema.target.as_ref().map(|r| r.key.clone()))
            .flatten();
        let source = self.panels.schema.source.as_ref().map(|r| r.key.clone());
        if let Some(key) = source {
            self.read_schema(Side::Source, key, cx);
        }
        if let Some(key) = target {
            self.read_schema(Side::Target, key, cx);
        }
    }

    /// Reads up to [`DATA_ROWS`] rows of every table for the script.
    pub(super) fn read_schema_rows(&mut self, cx: &mut Context<Self>) {
        let sample = self.schema_sample();
        let panel = &mut self.panels.schema;
        let Some(tables) = panel
            .source
            .as_ref()
            .filter(|r| r.ready())
            .map(|r| r.catalog.tables.len())
        else {
            return;
        };
        if panel.busy() {
            return;
        }
        panel.rev += 1;
        if sample {
            panel.rows = samples::rows();
        } else {
            panel.rows.clear();
            panel.queue.extend((0..tables).map(Step::Rows));
            panel.steps = tables;
            self.run_next_schema_step(cx);
        }
        cx.notify();
    }

    pub(super) fn run_schema_checks(&mut self, cx: &mut Context<Self>) {
        let sample = self.schema_sample();
        let panel = &mut self.panels.schema;
        if panel.busy() || !panel.source.as_ref().is_some_and(Reading::ready) {
            return;
        }
        panel.rev += 1;
        if sample {
            panel.outcomes = panel
                .checks
                .checks
                .iter()
                .map(|c| outcome(Ok(Some(samples::check_count(c).to_string()))))
                .collect();
        } else {
            let count = panel.checks.checks.len();
            panel.outcomes = vec![Outcome::Waiting; count];
            panel.queue.extend((0..count).map(Step::Check));
            panel.steps = count;
            self.run_next_schema_step(cx);
        }
        cx.notify();
    }

    /// Stops sending queries. The one already sent ends on the server and
    /// its answer is dropped, so what it was for stays "not run".
    pub(super) fn stop_schema_queue(&mut self, cx: &mut Context<Self>) {
        let panel = &mut self.panels.schema;
        if let Some((_, step)) = panel.current.take() {
            panel.abandon(step);
        }
        for step in std::mem::take(&mut panel.queue) {
            panel.abandon(step);
        }
        panel.rev += 1;
        cx.notify();
    }

    // ---- descriptions ----------------------------------------------------

    /// Reads the loaded account's descriptions once.
    fn load_schema_notes(&mut self) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let account = match (&self.state.mode, &self.live_account) {
                (Mode::Live { .. }, Some(binding)) => Some(binding.account_id.clone()),
                _ => None,
            };
            let panel = &mut self.panels.schema;
            if account == panel.notes_account {
                return;
            }
            panel.notes = Notes::default();
            panel.notes_error = None;
            panel.notes_account = account;
            let Some(account) = &panel.notes_account else {
                return;
            };
            match note_store::default_dir() {
                Some(dir) => match note_store::load(&dir, account) {
                    Ok(notes) => panel.notes = notes,
                    Err(e) => panel.notes_error = Some(e),
                },
                None => panel.notes_error = Some(t("fabric_studio.schema.notes_no_folder")),
            }
        }
    }

    /// Descriptions are written to this computer.
    pub(super) fn schema_notes_kept(&self) -> bool {
        self.panels.schema.notes_account.is_some() && self.panels.schema.notes_error.is_none()
    }

    /// Saves the description being written, when it changed.
    pub(super) fn commit_schema_note(&mut self, cx: &mut Context<Self>) {
        let kept = self.schema_notes_kept();
        let panel = &mut self.panels.schema;
        let (Some(item), Some(path)) = (
            panel.source.as_ref().map(|r| r.key.clone()),
            panel.object.clone(),
        ) else {
            return;
        };
        if panel.view != View::Notes {
            return;
        }
        let text = panel.note_input.read(cx).value().trim().to_string();
        if panel.notes.get(&item, &path).unwrap_or_default() == text {
            return;
        }
        // Another window may have saved since: change the stored file, not
        // this window's older copy of it.
        #[cfg(not(target_arch = "wasm32"))]
        let store = panel
            .notes_account
            .clone()
            .filter(|_| kept)
            .zip(note_store::default_dir());
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((account, dir)) = &store {
            match note_store::load(dir, account) {
                Ok(notes) => panel.notes = notes,
                Err(e) => {
                    panel.message = Some((true, note_failed(&e)));
                    cx.notify();
                    return;
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        let _ = kept;
        if let Err(length) = panel.notes.set(&item, path, &text) {
            panel.message = Some((
                true,
                tf(
                    "fabric_studio.schema.note_too_long",
                    &[
                        ("length", length.to_string()),
                        ("limit", sqlly_fabric::schema::notes::MAX_NOTE.to_string()),
                    ],
                ),
            ));
            cx.notify();
            return;
        }
        panel.message = None;
        panel.rev += 1;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some((account, dir)) = &store
            && let Err(e) = note_store::save(dir, account, &panel.notes)
        {
            panel.message = Some((true, note_failed(&e.to_string())));
        }
        cx.notify();
    }

    pub(super) fn pick_schema_object(
        &mut self,
        row: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.commit_schema_note(cx);
        let panel = &mut self.panels.schema;
        panel.object = row.and_then(|ix| panel.objects.get(ix)).cloned();
        panel.rev += 1;
        let text = match (&panel.source, &panel.object) {
            (Some(r), Some(path)) => panel
                .notes
                .get(&r.key, path)
                .unwrap_or_default()
                .to_string(),
            _ => String::new(),
        };
        panel
            .note_input
            .clone()
            .update(cx, |input, cx| input.set_value(text, window, cx));
        cx.notify();
    }

    pub(super) fn set_schema_view(&mut self, view: View, cx: &mut Context<Self>) {
        if self.panels.schema.view == view {
            return;
        }
        self.commit_schema_note(cx);
        let panel = &mut self.panels.schema;
        panel.view = view;
        panel.object = None;
        panel.objects_dirty = true;
        panel.rev += 1;
        cx.notify();
    }

    // ---- scripts out -----------------------------------------------------

    /// Opens `sql` in a query tab, connected to the item it was made for
    /// when that is known. Nothing runs.
    pub(super) fn open_schema_sql(&mut self, sql: String, side: Side, cx: &mut Context<Self>) {
        match self.panels.schema.side(side).and_then(|r| r.conn.clone()) {
            Some(conn) => cx.emit(FabricStudioEvent::OpenEndpointSql {
                conn,
                sql: Some(sql),
            }),
            None => cx.emit(FabricStudioEvent::OpenSqlInNewTab(sql)),
        }
    }

    /// Runs `then` with a file or folder the user picks.
    fn pick_schema_path(
        &mut self,
        folder: bool,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, PathBuf, &mut Context<Self>) + 'static,
    ) {
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: None,
        });
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    then(this, path, cx);
                }
            });
        })
        .detach();
    }

    /// A DuckDB tab that writes the chosen table from OneLake to a file on
    /// this computer once the user runs it.
    pub(super) fn export_schema_table(&mut self, cx: &mut Context<Self>) {
        self.pick_schema_path(true, cx, |this, folder, cx| {
            let panel = &mut this.panels.schema;
            let (Some(reading), Some(path)) = (&panel.source, &panel.object) else {
                return;
            };
            let Some(table) = reading.catalog.table(&path.schema, &path.object) else {
                return;
            };
            match export_script(&reading.key, table, panel.file, &folder.to_string_lossy()) {
                Ok(sql) => {
                    let title = table.full_name();
                    cx.emit(FabricStudioEvent::OpenDuckDbQuery { title, sql });
                }
                Err(e) => {
                    panel.message = Some((
                        true,
                        tf("fabric_studio.schema.export_failed", &[("error", e)]),
                    ));
                }
            }
            cx.notify();
        });
    }

    /// Writes the SQL project into a new folder below the one chosen.
    pub(super) fn save_schema_project(&mut self, cx: &mut Context<Self>) {
        self.pick_schema_path(true, cx, |this, folder, cx| {
            let Some(reading) = &this.panels.schema.source else {
                return;
            };
            let name = this.item_name(&reading.key);
            let files = project::files(&name, &reading.catalog);
            let root = folder.join(project::file_word(&name));
            let shown = root.display().to_string();
            let write = cx.background_spawn(async move {
                // Fails when the folder exists, so no file is written over.
                std::fs::create_dir(&root)?;
                for file in files {
                    let path = root.join(&file.path);
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(path, file.text)?;
                }
                std::io::Result::Ok(())
            });
            cx.spawn(async move |this, cx| {
                let result = write.await;
                let _ = this.update(cx, |this, cx| {
                    this.panels.schema.message = Some(match result {
                        Ok(()) => (
                            false,
                            tf("fabric_studio.schema.project_saved", &[("folder", shown)]),
                        ),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (
                            true,
                            tf("fabric_studio.schema.project_exists", &[("folder", shown)]),
                        ),
                        Err(e) => (
                            true,
                            tf(
                                "fabric_studio.schema.project_failed",
                                &[("folder", shown), ("error", e.to_string())],
                            ),
                        ),
                    });
                    cx.notify();
                });
            })
            .detach();
        });
    }

    // ---- migration -------------------------------------------------------

    pub(super) fn open_migration_file(&mut self, cx: &mut Context<Self>) {
        self.pick_schema_path(false, cx, |this, path, cx| {
            let read = move || {
                let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                decode_script(&bytes)
            };
            this.migrate_from(read, cx);
        });
    }

    pub(super) fn analyze_pasted_script(&mut self, cx: &mut Context<Self>) {
        let sql = self.panels.schema.script_input.read(cx).value().to_string();
        self.migrate_from(move || Ok(sql), cx);
    }

    pub(super) fn analyze_sample_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.panels
            .schema
            .script_input
            .clone()
            .update(cx, |input, cx| {
                input.set_value(samples::SQL_SERVER, window, cx)
            });
        self.migrate_from(|| Ok(samples::SQL_SERVER.to_string()), cx);
    }

    fn migrate_from(
        &mut self,
        script: impl FnOnce() -> Result<String, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let generation = self.generation;
        let panel = &mut self.panels.schema;
        panel.analyzing = true;
        panel.message = None;
        cx.notify();
        let work = cx.background_spawn(async move { script().map(|sql| analyze(&sql, &lint)) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                let panel = &mut this.panels.schema;
                panel.analyzing = false;
                match result {
                    Ok(migration) => panel.migration = Some(migration),
                    Err(e) => {
                        panel.message = Some((
                            true,
                            tf("fabric_studio.schema.migrate_unreadable", &[("error", e)]),
                        ));
                    }
                }
                panel.rev += 1;
                cx.notify();
            });
        })
        .detach();
    }
}

fn note_failed(error: &str) -> String {
    tf("fabric_studio.schema.note_failed", &[("error", error)])
}

impl PanelState {
    /// The plan and lists that follow from a catalog just read.
    fn catalog_read(&mut self, side: Side) {
        self.objects_dirty = true;
        if side == Side::Source
            && let Some(reading) = &self.source
        {
            self.checks = plan(&reading.catalog);
            self.outcomes = vec![Outcome::Waiting; self.checks.checks.len()];
        }
    }

    /// A catalog read that is dropped half way is no catalog: it must be
    /// read again, not shown as if it were whole.
    fn abandon(&mut self, step: Step) {
        if let Step::Part(side, _) = step
            && let Some(reading) = self.side_mut(side)
            && reading.status == Status::Reading
        {
            reading.status = Status::Failed(t("fabric_studio.schema.read_stopped"));
        }
    }

    /// What the object picker offers in this view.
    pub(super) fn list_objects(&mut self) {
        self.objects = match (&self.source, self.view) {
            (Some(r), View::Notes) => note_paths(&r.catalog),
            (Some(r), View::Load) => note_paths(&r.catalog)
                .into_iter()
                .filter(|p| p.column.is_none() && r.catalog.table(&p.schema, &p.object).is_some())
                .collect(),
            _ => Vec::new(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_masked_column_is_found_before_its_table_is_read() {
        let profile = sqlly_core::ConnectionProfile::azure_sql_entra_browser(
            "Sales",
            "x.datawarehouse.fabric.microsoft.com",
            "Sales",
        );
        let catalog = samples::dev();
        let table = catalog.table("dbo", "DimCustomer").unwrap();
        let sql = data_query(table, 10);
        let region = "Region".to_string();
        crate::tool_dialog::mask_by_format_for_test("other");
        assert!(!masked_columns(table, &sql, &profile).contains(&region));
        crate::tool_dialog::mask_by_format_for_test("Region");
        assert!(masked_columns(table, &sql, &profile).contains(&region));
    }
}
