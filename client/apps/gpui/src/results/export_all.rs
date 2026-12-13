//! Export All Result Tabs: every result set of the query tab written to its
//! own file in one folder, in one format, through the same exporters a
//! single-tab export uses.

#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

use super::*;

use std::path::{Path, PathBuf};

/// The longest tab-title part of a file name, in characters.
const MAX_TITLE_CHARS: usize = 60;

/// One result tab rendered for writing: the file-name stem and its bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResultFile {
    pub(crate) stem: String,
    pub(crate) bytes: Vec<u8>,
}

/// How a folder export went: the files written, in tab order, and the
/// failure that stopped it, if any.
#[derive(Debug, Default)]
pub(crate) struct ExportAllOutcome {
    pub(crate) written: Vec<PathBuf>,
    pub(crate) total: usize,
    pub(crate) failure: Option<(PathBuf, String)>,
}

/// The file-name stem for result tab `slot` of `count`: the zero-padded tab
/// position (so a folder listing keeps tab order) and the tab title with
/// anything a file system might reject folded to `_`.
pub(crate) fn result_file_stem(slot: usize, count: usize, title: &str) -> String {
    let width = count.max(1).to_string().len().max(2);
    let mut safe = String::new();
    let mut pending_separator = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() || ch == '-' || ch == '_' {
            if pending_separator && !safe.is_empty() {
                safe.push('_');
            }
            pending_separator = false;
            safe.push(ch);
        } else {
            pending_separator = true;
        }
    }
    let safe: String = safe.chars().take(MAX_TITLE_CHARS).collect();
    let safe = if safe.is_empty() {
        "result".to_string()
    } else {
        safe
    };
    format!("{:0width$}-{safe}", slot + 1)
}

/// `<stem>.<ext>` paths in `folder`, one per stem, that collide neither with
/// each other nor with a file already there. Names compare case-insensitively
/// because the common desktop file systems do; a taken name gets ` (2)`,
/// ` (3)`, … before the extension.
pub(crate) fn unique_result_paths(folder: &Path, stems: &[String], ext: &str) -> Vec<PathBuf> {
    let mut taken: HashSet<String> = std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().to_lowercase())
                .collect()
        })
        .unwrap_or_default();
    stems
        .iter()
        .map(|stem| {
            let mut name = format!("{stem}.{ext}");
            let mut n = 2usize;
            while taken.contains(&name.to_lowercase()) {
                name = format!("{stem} ({n}).{ext}");
                n += 1;
            }
            taken.insert(name.to_lowercase());
            folder.join(name)
        })
        .collect()
}

/// Write one file into `path` atomically (owner-only sibling temp + fsync +
/// rename) without syncing the parent directory yet — callers writing a batch
/// into one folder call [`sync_folder`] once at the end.
#[cfg(not(target_arch = "wasm32"))]
fn write_atomic_no_parent_sync(
    path: &Path,
    write_fn: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("export");
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", uuid::Uuid::new_v4()));
    let result = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        write_fn(&mut file)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Sync a directory once after a batch of atomic renames. Best-effort on Unix;
/// Windows has no directory handle sync.
#[cfg(not(target_arch = "wasm32"))]
fn sync_folder(folder: &Path) {
    #[cfg(unix)]
    if let Ok(dir) = std::fs::File::open(folder) {
        let _ = dir.sync_all();
    }
    #[cfg(not(unix))]
    let _ = folder;
}

/// Write each file into `folder` under a de-duplicated name, stopping at the
/// first failure so the outcome names the file that could not be written.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn write_result_files(
    folder: &Path,
    files: &[ResultFile],
    ext: &str,
) -> ExportAllOutcome {
    let stems: Vec<String> = files.iter().map(|file| file.stem.clone()).collect();
    let paths = unique_result_paths(folder, &stems, ext);
    let mut outcome = ExportAllOutcome {
        total: files.len(),
        ..ExportAllOutcome::default()
    };
    #[cfg(not(target_arch = "wasm32"))]
    {
        use std::io::Write as _;
        for (file, path) in files.iter().zip(paths) {
            match write_atomic_no_parent_sync(&path, |f| f.write_all(&file.bytes)) {
                Ok(()) => outcome.written.push(path),
                Err(error) => {
                    outcome.failure = Some((path, error.to_string()));
                    break;
                }
            }
        }
        if !outcome.written.is_empty() {
            sync_folder(folder);
        }
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (paths, &mut outcome);
    }
    outcome
}

/// One tab's owned export input handed to the background writer so tabs are
/// rendered and written one-by-one (peak memory is 1 rendered tab, not N).
#[cfg(not(target_arch = "wasm32"))]
enum TabExportJob {
    Workbook {
        stem: String,
        workbook: crate::xlsx_workbook::Workbook,
    },
    Table {
        stem: String,
        columns: Vec<ResultColumn>,
        rows: Vec<Vec<CellValue>>,
    },
}

#[cfg(not(target_arch = "wasm32"))]
impl TabExportJob {
    fn stem(&self) -> &str {
        match self {
            TabExportJob::Workbook { stem, .. } | TabExportJob::Table { stem, .. } => stem,
        }
    }
}

/// Render and atomically write each tab one-by-one on a background thread,
/// syncing the parent folder once at the end.
#[cfg(not(target_arch = "wasm32"))]
fn write_tab_export_jobs(
    folder: &Path,
    jobs: Vec<TabExportJob>,
    format: ExportFormat,
    db: sqlly_lang::sqlmodel::DatabaseType,
    opts: &crate::export_options::ExportOptions,
    ext: &str,
) -> ExportAllOutcome {
    use std::io::Write as _;
    let stems: Vec<String> = jobs.iter().map(|j| j.stem().to_string()).collect();
    let paths = unique_result_paths(folder, &stems, ext);
    let mut outcome = ExportAllOutcome {
        total: jobs.len(),
        ..ExportAllOutcome::default()
    };
    for (job, path) in jobs.into_iter().zip(paths) {
        let write_res = match job {
            TabExportJob::Workbook { workbook, .. } => write_atomic_no_parent_sync(&path, |f| {
                let mut writer = std::io::BufWriter::with_capacity(128 * 1024, f);
                sqlly_services::report::xlsx::write_to_writer(&workbook, &mut writer)?;
                writer.flush()
            }),
            TabExportJob::Table { columns, rows, .. } => {
                let bytes = if format.is_binary() {
                    export_bytes_for_format(format, &columns, &rows)
                } else {
                    export_text_for_format_with(format, db, &columns, &rows, opts)
                        .map(String::into_bytes)
                };
                match bytes {
                    Some(bytes) => write_atomic_no_parent_sync(&path, |f| f.write_all(&bytes)),
                    None => continue,
                }
            }
        };
        match write_res {
            Ok(()) => outcome.written.push(path),
            Err(error) => {
                outcome.failure = Some((path, error.to_string()));
                break;
            }
        }
    }
    if !outcome.written.is_empty() {
        sync_folder(folder);
    }
    outcome
}

/// The toast / Messages line for a finished folder export.
pub(crate) fn export_all_outcome_message(folder: &Path, outcome: &ExportAllOutcome) -> String {
    let folder_path = folder.display().to_string();
    if let Some((path, error)) = &outcome.failure {
        return crate::localization::format(
            "results.export_all.write_failed",
            &[
                ("file_count", &outcome.written.len().to_string()),
                ("total_count", &outcome.total.to_string()),
                ("file_path", &path.display().to_string()),
                ("error", error),
            ],
        );
    }
    if outcome.written.len() == 1 {
        crate::localization::format(
            "results.export_all.files_written_one",
            &[("folder_path", &folder_path)],
        )
    } else {
        crate::localization::format(
            "results.export_all.files_written_many",
            &[
                ("file_count", &outcome.written.len().to_string()),
                ("folder_path", &folder_path),
            ],
        )
    }
}

impl ResultsView {
    /// Open the Export dropdown in "every result tab" mode: picking a format
    /// there exports all tabs to a folder instead of copying the active one.
    pub fn open_export_all_menu(&mut self, cx: &mut Context<Self>) {
        self.show_export_menu = true;
        self.export_all_mode = true;
        cx.notify();
    }

    /// Whether any result tab exists to export.
    pub(crate) fn has_result_sets(&self) -> bool {
        !self.result_sets.is_empty()
    }

    /// Render every result tab in `format`, each exactly as exporting that
    /// tab alone would: its visible (sorted/filtered) rows with export masks,
    /// the user's formula guard for CSV/TSV, the grid-as-shown workbook for
    /// XLSX. Spill-backed tabs stop at [`result_export::EXPORT_MAX_ROWS`];
    /// the slots that were cut short come back second.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn result_files_for_all_slots(
        &mut self,
        format: ExportFormat,
        cx: &mut Context<Self>,
    ) -> (Vec<ResultFile>, Vec<usize>) {
        let count = self.result_sets.len();
        let opts = adhoc_export_options(format, &self.effective_export_prefs());
        let db = self.source_db_type();
        let mut files = Vec::with_capacity(count);
        let mut truncated_slots = Vec::new();
        for slot in 0..count {
            if format == ExportFormat::Xlsx {
                self.prepare_excel_export(slot, cx);
            }
            let Some(columns) = self.result_sets.get(slot).map(|rs| rs.columns.clone()) else {
                continue;
            };
            let (rows, truncated) =
                self.visible_rows_for_slot_capped(slot, result_export::EXPORT_MAX_ROWS, cx);
            if truncated {
                truncated_slots.push(slot);
            }
            let prefs = self.effective_formatting_for_slot(slot);
            let rows = crate::result_cell_format::apply_export_masks(&columns, rows, &prefs);
            let bytes = if format == ExportFormat::Xlsx {
                Some(self.excel_workbook(slot, &columns, &rows, cx))
            } else if format.is_binary() {
                export_bytes_for_format(format, &columns, &rows)
            } else {
                export_text_for_format_with(format, db, &columns, &rows, &opts)
                    .map(String::into_bytes)
            };
            if let Some(bytes) = bytes {
                files.push(ResultFile {
                    stem: result_file_stem(slot, count, &self.result_set_label(slot)),
                    bytes,
                });
            }
        }
        (files, truncated_slots)
    }

    /// Gather per-tab export inputs without serializing them on the UI thread,
    /// so the background worker can render and write each tab one-by-one.
    #[cfg(not(target_arch = "wasm32"))]
    fn collect_tab_export_jobs(
        &mut self,
        format: ExportFormat,
        cx: &mut Context<Self>,
    ) -> (
        Vec<TabExportJob>,
        sqlly_lang::sqlmodel::DatabaseType,
        crate::export_options::ExportOptions,
    ) {
        let count = self.result_sets.len();
        let opts = adhoc_export_options(format, &self.effective_export_prefs());
        let db = self.source_db_type();
        let mut jobs = Vec::with_capacity(count);
        let mut truncated_slots = Vec::new();
        for slot in 0..count {
            if format == ExportFormat::Xlsx {
                self.prepare_excel_export(slot, cx);
            }
            let Some(columns) = self.result_sets.get(slot).map(|rs| rs.columns.clone()) else {
                continue;
            };
            let (rows, truncated) =
                self.visible_rows_for_slot_capped(slot, result_export::EXPORT_MAX_ROWS, cx);
            if truncated {
                truncated_slots.push(slot);
            }
            let prefs = self.effective_formatting_for_slot(slot);
            let rows = crate::result_cell_format::apply_export_masks(&columns, rows, &prefs);
            let stem = result_file_stem(slot, count, &self.result_set_label(slot));
            if format == ExportFormat::Xlsx {
                let workbook = self.build_excel_workbook(slot, &columns, &rows, cx);
                jobs.push(TabExportJob::Workbook { stem, workbook });
            } else {
                jobs.push(TabExportJob::Table {
                    stem,
                    columns,
                    rows,
                });
            }
        }
        for slot in truncated_slots {
            self.note_truncated_export_for_slot(slot, cx);
        }
        for slot in 0..count {
            self.note_preview_cells_in_export(slot, cx);
        }
        (jobs, db, opts)
    }

    /// Export every result tab in `format`: read any on-disk rows first,
    /// ask for the folder first (so cancel does zero work), then render and
    /// write each tab one-by-one off the UI thread and report how many landed.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn export_all_to_folder(
        &mut self,
        format: ExportFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui_component::WindowExt as _;
        self.show_export_menu = false;
        self.export_all_mode = false;
        if self.result_sets.is_empty() {
            let msg = crate::localization::text("results.export_all.no_result_sets");
            self.last_export_notice = Some(msg.clone());
            window.push_notification(gpui_component::notification::Notification::info(msg), cx);
            cx.notify();
            return;
        }
        let wants = self.spill_prefixes_wanted_for_all(result_export::EXPORT_MAX_ROWS);
        if !wants.is_empty() {
            let rows: usize = wants
                .iter()
                .map(|&(slot, limit)| self.spill_read_count(slot, limit))
                .sum();
            let caption = crate::localization::format(
                "results.grid_menu.export.preparing_spill_rows",
                &[("row_count", &rows.to_string())],
            );
            let weak = cx.weak_entity();
            let handle = window.window_handle();
            if self.defer_until_spill_prefixes(wants, caption, cx, move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ =
                        weak.update(cx, |this, cx| this.export_all_to_folder(format, window, cx));
                });
            }) {
                return;
            }
        }
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(crate::localization::text("results.export_all.folder_prompt").into()),
        });
        let ext = format.extension();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(folder) = paths.into_iter().next() else {
                return;
            };
            let Ok((jobs, db, opts)) =
                this.update(cx, |this, cx| this.collect_tab_export_jobs(format, cx))
            else {
                return;
            };
            let target = folder.clone();
            let outcome = cx
                .background_executor()
                .spawn(async move { write_tab_export_jobs(&target, jobs, format, db, &opts, ext) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.note_export_all_outcome(&folder, &outcome, window, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Browser build: there is no folder to write into. The menu never
    /// offers the action there; this only closes the menu.
    #[cfg(target_arch = "wasm32")]
    pub fn export_all_to_folder(
        &mut self,
        _format: ExportFormat,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_export_menu = false;
        self.export_all_mode = false;
        cx.notify();
    }

    /// Record a folder export's outcome in Messages and a toast.
    #[cfg(not(target_arch = "wasm32"))]
    fn note_export_all_outcome(
        &mut self,
        folder: &Path,
        outcome: &ExportAllOutcome,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui_component::WindowExt as _;
        let msg = export_all_outcome_message(folder, outcome);
        self.last_export_notice = Some(msg.clone());
        self.messages.push(msg.clone());
        let notification = if outcome.failure.is_some() {
            self.show_messages = true;
            gpui_component::notification::Notification::error(msg)
        } else {
            gpui_component::notification::Notification::success(msg)
        };
        window.push_notification(notification, cx);
        cx.notify();
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;

    #[test]
    fn stems_keep_tab_order_and_fold_unsafe_characters() {
        assert_eq!(result_file_stem(0, 3, "Results 1"), "01-Results_1");
        assert_eq!(result_file_stem(9, 12, "Orders / 2026?"), "10-Orders_2026");
        assert_eq!(result_file_stem(4, 120, "a:b*c"), "005-a_b_c");
        // Path separators, dots and reserved characters never reach the name.
        assert_eq!(result_file_stem(0, 1, "../../etc/passwd"), "01-etc_passwd");
        assert_eq!(result_file_stem(0, 1, "  ...  "), "01-result");
        assert_eq!(result_file_stem(1, 2, "Ventas año"), "02-Ventas_año");
        let long = "x".repeat(200);
        assert_eq!(
            result_file_stem(0, 1, &long).chars().count(),
            3 + MAX_TITLE_CHARS
        );
    }

    #[test]
    fn unique_paths_skip_each_other_and_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("01-Results.CSV"), b"old").unwrap();
        let stems = vec![
            "01-Results".to_string(),
            "02-Orders".to_string(),
            "02-orders".to_string(),
        ];
        let paths = unique_result_paths(dir.path(), &stems, "csv");
        let names: Vec<String> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["01-Results (2).csv", "02-Orders.csv", "02-orders (2).csv"]
        );
        assert!(paths.iter().all(|p| p.parent() == Some(dir.path())));
    }

    #[test]
    fn write_result_files_writes_each_tab_and_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("01-Results_1.csv"), b"keep me").unwrap();
        let files = vec![
            ResultFile {
                stem: "01-Results_1".into(),
                bytes: b"id\n1\n".to_vec(),
            },
            ResultFile {
                stem: "02-Results_2".into(),
                bytes: b"name\nx\n".to_vec(),
            },
        ];
        let outcome = write_result_files(dir.path(), &files, "csv");
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.total, 2);
        assert_eq!(outcome.written.len(), 2);
        assert_eq!(
            std::fs::read(dir.path().join("01-Results_1.csv")).unwrap(),
            b"keep me"
        );
        assert_eq!(
            std::fs::read(dir.path().join("01-Results_1 (2).csv")).unwrap(),
            b"id\n1\n"
        );
        assert_eq!(
            std::fs::read(dir.path().join("02-Results_2.csv")).unwrap(),
            b"name\nx\n"
        );
        let message = export_all_outcome_message(dir.path(), &outcome);
        assert!(message.contains('2') && message.contains(&dir.path().display().to_string()));
    }

    #[test]
    fn write_result_files_reports_the_file_that_failed() {
        let dir = tempfile::tempdir().unwrap();
        // A plain file where the folder should be: nothing can be written.
        let folder = dir.path().join("not-a-folder");
        std::fs::write(&folder, b"x").unwrap();
        let files = vec![ResultFile {
            stem: "01-Results_1".into(),
            bytes: b"a".to_vec(),
        }];
        let outcome = write_result_files(&folder, &files, "csv");
        assert!(outcome.written.is_empty());
        let (path, _error) = outcome.failure.as_ref().expect("write must fail");
        assert_eq!(path, &folder.join("01-Results_1.csv"));
        let message = export_all_outcome_message(&folder, &outcome);
        assert!(message.contains("01-Results_1.csv"), "{message}");
    }
}
