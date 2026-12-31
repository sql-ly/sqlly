//! Model statistics from a VPAX or storage JSON file.

use sqlly_fabric::models::vpax::VpaxModel;
use sqlly_fabric::table_health::megabytes;
use sqlly_fabric::vertipaq::{
    VertiPaqModelReport, analyze_vertipaq, vertipaq_to_csv, vertipaq_to_markdown,
};

use super::*;

/// Findings listed above the grid; the exports hold all of them.
const FINDINGS_SHOWN: usize = 6;

#[derive(Default)]
pub(super) struct Statistics {
    opened: Option<Rc<Opened>>,
    loading: bool,
    /// Why the last file was not opened or saved.
    problem: Option<String>,
    saved: Option<String>,
    by_table: bool,
    grid: grid_cache::GridCache<(GridSignature, bool), Grid>,
}

struct Opened {
    /// File name, or the sample's model name.
    source: String,
    model: VpaxModel,
    report: VertiPaqModelReport,
    /// Already a VPAX file, so saving one again would only lose detail.
    from_vpax: bool,
    opened_at: DateTime<Utc>,
}

impl Opened {
    fn new(source: String, model: VpaxModel, from_vpax: bool) -> Self {
        let name = if model.name.is_empty() {
            &source
        } else {
            &model.name
        };
        Self {
            report: analyze_vertipaq(name, model.storage_rows()),
            source,
            model,
            from_vpax,
            opened_at: Utc::now(),
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn open_file(path: &std::path::Path) -> Result<(String, VpaxModel, bool), String> {
    use sqlly_fabric::models::vpax::{DAX_MODEL_PART, parse_dax_model};
    let source = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let bytes = sqlly_services::vpax_package::read_file(path)?;
    let is_json = path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if is_json {
        let text = String::from_utf8_lossy(&bytes);
        let rows =
            sqlly_fabric::vertipaq::parse_vertipaq_dmv_json(text.trim_start_matches('\u{feff}'))?;
        let name = source
            .rsplit_once('.')
            .map_or(source.as_str(), |(stem, _)| stem);
        let model = VpaxModel::from_columns(name, &rows);
        return Ok((source, model, false));
    }
    let parts = sqlly_services::vpax_package::read_parts(&bytes, &[DAX_MODEL_PART])
        .map_err(|e| e.to_string())?;
    let part = parts.into_iter().next().flatten().unwrap_or_default();
    let model = parse_dax_model(&part).map_err(|e| e.to_string())?;
    Ok((source, model, true))
}

fn table_set(opened: &Opened) -> crate::tool_dialog::ToolQuerySet {
    let columns = vec![
        text_column("fabric_studio.health.col_table"),
        number_column("fabric_studio.models.col_rows"),
        number_column("fabric_studio.models.col_columns"),
        number_column("fabric_studio.models.col_bytes"),
        text_column("fabric_studio.models.col_share"),
        number_column("fabric_studio.models.col_data"),
        number_column("fabric_studio.models.col_dictionary"),
        number_column("fabric_studio.models.col_hierarchies"),
    ];
    let row_counts: HashMap<&str, Option<u64>> = opened
        .model
        .tables
        .iter()
        .map(|t| (t.name.as_str(), t.rows))
        .collect();
    let rows = opened
        .report
        .tables
        .iter()
        .map(|t| {
            let rows = row_counts.get(t.table_name.as_str()).copied().flatten();
            vec![
                CellValue::String(t.table_name.clone()),
                number_cell(rows),
                number_cell(Some(t.column_count as u64)),
                number_cell(Some(t.total_bytes)),
                CellValue::String(format!("{:.2}%", t.pct_of_model)),
                number_cell(Some(t.data_bytes)),
                number_cell(Some(t.dictionary_bytes)),
                number_cell(Some(t.hierarchy_bytes)),
            ]
        })
        .collect();
    crate::tool_dialog::ToolQuerySet { columns, rows }
}

fn column_set(opened: &Opened) -> crate::tool_dialog::ToolQuerySet {
    let columns = vec![
        text_column("fabric_studio.health.col_table"),
        text_column("fabric_studio.models.col_column"),
        text_column("fabric_studio.models.col_type"),
        number_column("fabric_studio.models.col_distinct"),
        number_column("fabric_studio.models.col_bytes"),
        text_column("fabric_studio.models.col_share"),
        number_column("fabric_studio.models.col_data"),
        number_column("fabric_studio.models.col_dictionary"),
        number_column("fabric_studio.models.col_hierarchies"),
        text_column("fabric_studio.models.col_encoding"),
    ];
    let rows = opened
        .report
        .columns
        .iter()
        .map(|c| {
            vec![
                CellValue::String(c.table_name.clone()),
                CellValue::String(c.column_name.clone()),
                CellValue::String(c.data_type.clone()),
                number_cell(Some(c.cardinality)),
                number_cell(Some(c.total_bytes)),
                CellValue::String(format!("{:.2}%", c.pct_of_model)),
                number_cell(Some(c.data_bytes)),
                number_cell(Some(c.dictionary_bytes)),
                number_cell(Some(c.hierarchy_bytes)),
                text_cell(c.encoding.clone()),
            ]
        })
        .collect();
    crate::tool_dialog::ToolQuerySet { columns, rows }
}

impl FabricStudioView {
    #[cfg(not(target_arch = "wasm32"))]
    fn open_model_statistics(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        let generation = self.generation;
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let _ = weak.update(cx, |this, cx| {
                this.panels.models.statistics.loading = true;
                cx.notify();
            });
            let read = cx.background_spawn(async move { open_file(&path) }).await;
            let _ = weak.update(cx, |this, cx| {
                // Another account or the sample was opened meanwhile.
                if this.generation != generation {
                    return;
                }
                let statistics = &mut this.panels.models.statistics;
                statistics.loading = false;
                statistics.saved = None;
                match read {
                    Ok((source, model, from_vpax)) => {
                        statistics.problem = None;
                        statistics.opened = Some(Rc::new(Opened::new(source, model, from_vpax)));
                    }
                    Err(e) => statistics.problem = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save_model_statistics(&mut self, cx: &mut Context<Self>) {
        let Some(opened) = self.panels.models.statistics.opened.clone() else {
            return;
        };
        let parts = match opened.model.to_parts(env!("CARGO_PKG_VERSION"), Utc::now()) {
            Ok(parts) => parts,
            Err(e) => {
                self.panels.models.statistics.problem = Some(e.to_string());
                cx.notify();
                return;
            }
        };
        let name = format!(
            "{}.vpax",
            opened.report.model_name.replace(['/', '\\', ':'], "_")
        );
        let rx = cx.prompt_for_new_path(&crate::results::default_export_directory(), Some(&name));
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(path))) = rx.await else {
                return;
            };
            let shown = path.display().to_string();
            let written = cx
                .background_spawn(async move {
                    std::fs::write(path, sqlly_services::report::xlsx::zip_archive(&parts))
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                let statistics = &mut this.panels.models.statistics;
                match written {
                    Ok(()) => {
                        statistics.problem = None;
                        statistics.saved = Some(shown);
                    }
                    Err(e) => statistics.problem = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(target_arch = "wasm32")]
    fn open_model_statistics(&mut self, _cx: &mut Context<Self>) {}

    #[cfg(target_arch = "wasm32")]
    fn save_model_statistics(&mut self, _cx: &mut Context<Self>) {}

    fn copy_model_statistics(&mut self, markdown: bool, cx: &mut Context<Self>) {
        let Some(opened) = self.panels.models.statistics.opened.clone() else {
            return;
        };
        let text = if markdown {
            vertipaq_to_markdown(&opened.report)
        } else {
            vertipaq_to_csv(&opened.report)
        };
        self.copy(text, "fabric_studio.notices.copied", cx);
    }

    pub(super) fn render_model_statistics(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let web = cfg!(target_arch = "wasm32");
        if self.state.is_sample() && self.panels.models.statistics.opened.is_none() {
            let model = sample_models::sample_statistics();
            let source = model.name.clone();
            self.panels.models.statistics.opened = Some(Rc::new(Opened::new(source, model, false)));
        }
        let statistics = &self.panels.models.statistics;
        let open = |cx: &mut Context<Self>| {
            Button::new("fabric-models-open-file")
                .small()
                .label(t("fabric_studio.models.open_file"))
                .on_click(cx.listener(|this, _, _, cx| this.open_model_statistics(cx)))
        };
        if statistics.loading {
            return self.render_center_state(
                AppIcon::Loading,
                t("fabric_studio.models.opening_file"),
                String::new(),
                None,
            );
        }
        let problem = statistics.problem.as_ref().map(|reason| {
            warning_line(tf(
                "fabric_studio.models.file_failed",
                &[("reason", reason)],
            ))
        });
        let Some(opened) = statistics.opened.clone() else {
            let empty = self.render_center_state(
                ICON,
                t("fabric_studio.models.statistics_title"),
                t("fabric_studio.models.statistics_body"),
                Some(primary_button(open(cx), web)),
            );
            return match problem {
                Some(line) => tab_page(tab_top().child(line), empty),
                None => empty,
            };
        };
        let by_table = statistics.by_table;
        let copy = |id: &'static str, label: &str, markdown: bool, cx: &mut Context<Self>| {
            Button::new(id).small().outline().label(t(label)).on_click(
                cx.listener(move |this, _, _, cx| this.copy_model_statistics(markdown, cx)),
            )
        };
        let view = cx.entity();
        let switch = segmented_control(
            "fabric-models-statistics-by",
            [
                (false, t("fabric_studio.models.by_column")),
                (true, t("fabric_studio.models.by_table")),
            ],
            by_table,
            move |by_table, _window, app| {
                view.update(app, |this, cx| {
                    this.panels.models.statistics.by_table = by_table;
                    cx.notify();
                });
            },
        );
        let save = (!opened.from_vpax && !web).then(|| {
            Button::new("fabric-models-save-vpax")
                .small()
                .outline()
                .label(t("fabric_studio.models.save_vpax"))
                .tooltip(t("fabric_studio.models.save_vpax_tooltip"))
                .on_click(cx.listener(|this, _, _, cx| this.save_model_statistics(cx)))
        });
        let mut about = tf(
            "fabric_studio.models.statistics_scope",
            &[
                ("file", opened.source.clone()),
                ("size", megabytes(opened.report.total_bytes)),
                ("tables", opened.report.tables.len().to_string()),
                ("columns", opened.report.columns.len().to_string()),
            ],
        );
        if let Some(at) = &opened.model.extracted_at {
            // Some tools write a time without a zone or in another form.
            let at = DateTime::parse_from_rfc3339(at)
                .map_or_else(|_| at.clone(), |at| crate::fabric_studio::utc(at.to_utc()));
            about.push_str(" · ");
            about.push_str(&tf("fabric_studio.models.statistics_age", &[("time", at)]));
        }
        let findings = &opened.report.findings;
        let hidden = findings.len().saturating_sub(FINDINGS_SHOWN);
        let broken = opened
            .model
            .relationships
            .iter()
            .filter(|r| r.missing_keys > 0)
            .count();
        let top = tab_top()
            .child(
                button_row()
                    .child(primary_button(open(cx), web))
                    .child(switch)
                    .child(div().flex_1())
                    .children(save)
                    .child(copy(
                        "fabric-models-statistics-csv",
                        "fabric_studio.health.copy_csv",
                        false,
                        cx,
                    ))
                    .child(copy(
                        "fabric-models-statistics-md",
                        "fabric_studio.health.copy_markdown",
                        true,
                        cx,
                    )),
            )
            .children(problem)
            .children(
                statistics
                    .saved
                    .as_ref()
                    .map(|path| dim_line(tf("fabric_studio.models.file_saved", &[("path", path)]))),
            )
            .child(dim_line(about))
            .when(broken > 0, |d| {
                d.child(warning_line(tf(
                    "fabric_studio.models.broken_relationships",
                    &[("count", broken)],
                )))
            })
            .children(
                findings
                    .iter()
                    .take(FINDINGS_SHOWN)
                    .map(|f| warning_line(format!("{} {}", f.message, f.recommendation))),
            )
            .when(hidden > 0, |d| {
                d.child(dim_line(tf(
                    "fabric_studio.models.more_findings",
                    &[("count", hidden)],
                )))
            });
        let signature = (
            (
                self.generation,
                opened.source.clone(),
                opened.opened_at,
                crate::localization::chrome_revision(),
            ),
            by_table,
        );
        let grid = statistics.grid.get_or_build(signature, || {
            let set = if by_table {
                table_set(&opened)
            } else {
                column_set(&opened)
            };
            crate::tool_dialog::build_result_grid(&set, cx)
        });
        tab_page(top, div().size_full().children(grid).into_any_element())
    }
}
