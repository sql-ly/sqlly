//! One page of a folder at a time, with preview, download and query.

use super::*;

impl FabricStudioView {
    pub(super) fn render_files(&self, item: &Item, cx: &mut Context<Self>) -> AnyElement {
        let browser = self
            .panels
            .onelake_ops
            .data
            .browser
            .as_ref()
            .filter(|b| b.item == item.key);
        let Some(browser) = browser else {
            return self.render_ops_start(None, cx);
        };
        let page = match &browser.page {
            Load::Ready(page) => page,
            Load::Failed(f) => return self.render_ops_start(Some(f), cx),
            _ => return self.render_ops_start(None, cx),
        };
        let mut body = div()
            .flex()
            .flex_col()
            .gap(s(8.0))
            .p(s(16.0))
            .child(self.render_folder_bar(browser, page, cx))
            .children(browser.saved.as_ref().map(|(path, state)| {
                let file = code(&shown_name(path));
                match state {
                    Load::Ready(to) => line(
                        Tone::Good,
                        tf(
                            "fabric_studio.onelake_ops.files.saved",
                            &[("file", file), ("path", code(to))],
                        ),
                    ),
                    Load::Failed(f) => line(
                        Tone::Warning,
                        tf(
                            "fabric_studio.onelake_ops.files.save_failed",
                            &[("file", file), ("message", failure_line(f))],
                        ),
                    ),
                    _ => line(
                        Tone::Info,
                        tf("fabric_studio.onelake_ops.files.saving", &[("file", file)]),
                    ),
                }
            }))
            .children(self.render_file_preview(browser, cx));
        if page.entries.is_empty() {
            return body
                .child(self.render_pane_empty(
                    t("fabric_studio.onelake_ops.files.empty_folder"),
                    String::new(),
                ))
                .into_any_element();
        }
        for (ix, entry) in page.entries.iter().enumerate() {
            body = body.child(self.render_file_row(ix, item, entry, cx));
        }
        body.into_any_element()
    }

    fn render_folder_bar(
        &self,
        browser: &Browser,
        page: &FolderPage,
        cx: &mut Context<Self>,
    ) -> Div {
        let up = parent_dir(&browser.dir);
        let previous = browser.before.last().cloned();
        let next = page.next.clone();
        let number = browser.before.len() + 1;
        wrap_row()
            .child(
                Button::new("fabric-onelake-up")
                    .small()
                    .outline()
                    .label(t("fabric_studio.onelake_ops.files.up"))
                    .disabled(up.is_none())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let (Some(up), Some(item)) = (up.clone(), this.ops_browsed_item()) {
                            this.open_folder(item, up, None, Vec::new(), cx);
                        }
                    })),
            )
            .child(name_cell(&format!("/{}", browser.dir)))
            .child(div().text_color(Theme::text_dim()).child(tf(
                "fabric_studio.onelake_ops.files.page",
                &[("page", number), ("count", page.entries.len())],
            )))
            .child(
                Button::new("fabric-onelake-previous")
                    .small()
                    .outline()
                    .label(t("fabric_studio.onelake_ops.files.previous"))
                    .disabled(previous.is_none())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(start) = previous.clone() {
                            this.turn_page(start, false, cx);
                        }
                    })),
            )
            .child(
                Button::new("fabric-onelake-next")
                    .small()
                    .outline()
                    .label(t("fabric_studio.onelake_ops.files.next"))
                    .disabled(next.is_none())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if next.is_some() {
                            this.turn_page(next.clone(), true, cx);
                        }
                    })),
            )
    }

    fn ops_browsed_item(&self) -> Option<ResourceKey> {
        self.panels
            .onelake_ops
            .data
            .browser
            .as_ref()
            .map(|b| b.item.clone())
    }

    fn turn_page(&mut self, start: Option<String>, forward: bool, cx: &mut Context<Self>) {
        let Some(browser) = self.panels.onelake_ops.data.browser.as_ref() else {
            return;
        };
        let mut before = browser.before.clone();
        if forward {
            before.push(browser.here.clone());
        } else {
            before.pop();
        }
        let (item, dir) = (browser.item.clone(), browser.dir.clone());
        self.open_folder(item, dir, start, before, cx);
    }

    fn render_file_row(
        &self,
        ix: usize,
        item: &Item,
        entry: &LogEntry,
        cx: &mut Context<Self>,
    ) -> Div {
        let row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .min_h(px(Theme::row_height()));
        if entry.is_dir {
            let dir = entry.path.clone();
            return row
                .child(
                    Button::new(("fabric-onelake-open", ix))
                        .small()
                        .outline()
                        .label(t("fabric_studio.onelake_ops.files.open"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some(item) = this.ops_browsed_item() {
                                this.open_folder(item, dir.clone(), None, Vec::new(), cx);
                            }
                        })),
                )
                .child(name_cell(&format!("{}/", entry.file_name())));
        }
        // The sample tenant has contents for these two folders only.
        let has_content = !self.state.is_sample()
            || entry.path.starts_with("Files/reference/")
            || entry.path.starts_with("Files/exports/");
        let (previewed, saved) = (entry.clone(), entry.clone());
        let row = row
            .child(name_cell(entry.file_name()))
            .child(
                div()
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .child(bytes_text(entry.size)),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .child(time_or(entry.last_modified, unknown)),
            )
            .child(
                Button::new(("fabric-onelake-preview", ix))
                    .small()
                    .ghost()
                    .label(t("fabric_studio.onelake_ops.files.preview"))
                    .disabled(!has_content)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.preview_file(previewed.clone(), cx);
                    })),
            );
        #[cfg(not(target_arch = "wasm32"))]
        let row = row.child(
            Button::new(("fabric-onelake-save", ix))
                .small()
                .ghost()
                .label(t("fabric_studio.onelake_ops.files.download"))
                .disabled(!has_content || saved.size > DOWNLOAD_MAX_BYTES)
                .when(saved.size > DOWNLOAD_MAX_BYTES, |b| {
                    b.tooltip(tf(
                        "fabric_studio.onelake_ops.files.too_large_to_save",
                        &[("size", bytes_text(DOWNLOAD_MAX_BYTES))],
                    ))
                })
                .on_click(cx.listener(move |this, _, _, cx| this.save_file(saved.clone(), cx))),
        );
        #[cfg(target_arch = "wasm32")]
        let _ = (saved, DOWNLOAD_MAX_BYTES);
        let Some(relative) = entry.path.strip_prefix("Files/") else {
            return row;
        };
        let data_file = [".parquet", ".csv", ".tsv", ".json", ".jsonl", ".ndjson"]
            .iter()
            .any(|ext| relative.to_ascii_lowercase().ends_with(ext));
        // DuckDB would read these characters as a pattern over other files.
        if !data_file || relative.contains(['*', '?', '[', '{']) {
            return row;
        }
        let target = OneLakeTarget::FilesFolder {
            workspace_id: item.key.workspace_id.clone(),
            lakehouse_id: item.key.item_id.clone(),
            relative_path: relative.to_string(),
            format: OneLakeFileFormat::Auto,
        };
        let Ok(spec) = generate_duckdb_query(&target, Some(100), true) else {
            return row;
        };
        let title = shown_name(entry.file_name());
        row.child(
            Button::new(("fabric-onelake-duckdb", ix))
                .small()
                .ghost()
                .label(t("fabric_studio.table_health.duckdb_button"))
                .tooltip(t("fabric_studio.table_health.duckdb_button_tooltip"))
                .on_click(cx.listener(move |_this, _, _, cx| {
                    cx.emit(FabricStudioEvent::OpenDuckDbQuery {
                        title: title.clone(),
                        sql: spec.sql.clone(),
                    });
                })),
        )
    }

    fn render_file_preview(&self, browser: &Browser, cx: &mut Context<Self>) -> Option<Div> {
        let (file, load) = browser.preview.as_ref()?;
        let title = tf(
            "fabric_studio.onelake_ops.files.preview_title",
            &[("file", code(&shown_name(file.file_name())))],
        );
        let pane = div()
            .flex()
            .flex_col()
            .gap(s(8.0))
            .p(s(12.0))
            .border_1()
            .border_color(Theme::border())
            .child(
                wrap_row()
                    .child(code_text(title))
                    .child(div().flex_1())
                    .child(
                        Button::new("fabric-onelake-close-preview")
                            .small()
                            .ghost()
                            .label(t("fabric_studio.onelake_ops.files.close_preview"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(b) = this.panels.onelake_ops.data.browser.as_mut() {
                                    b.preview = None;
                                }
                                cx.notify();
                            })),
                    ),
            );
        let pane = match load {
            Load::Failed(f) => pane.child(line(Tone::Warning, failure_line(f))),
            Load::Ready(None) => pane.child(line(
                Tone::Info,
                t("fabric_studio.onelake_ops.files.too_large_to_preview"),
            )),
            Load::Ready(Some(p)) => {
                let pane = pane.when(p.truncated, |d| {
                    d.child(line(
                        Tone::Info,
                        t("fabric_studio.onelake_ops.files.preview_cut"),
                    ))
                });
                if p.columns.is_empty() {
                    let text: String = p
                        .text_preview
                        .as_deref()
                        .unwrap_or_default()
                        .lines()
                        .take(60)
                        .map(|l| {
                            let short: String = l.chars().take(400).collect();
                            shown_name(&short) + "\n"
                        })
                        .collect();
                    pane.child(
                        div()
                            .font_family(mono())
                            .whitespace_normal()
                            .text_color(Theme::text())
                            .child(text),
                    )
                } else {
                    pane.child(self.preview_grid(file, p, cx))
                }
            }
            _ => pane.child(t("fabric_studio.onelake_ops.progress.reading")),
        };
        Some(pane)
    }

    /// The file's own column names are data, not catalog keys, so this grid
    /// is built apart from [`Self::ops_grid`].
    fn preview_grid(&self, file: &LogEntry, p: &FilePreview, cx: &mut Context<Self>) -> Div {
        let sig = format!("{}|preview|{}|{}", self.generation, file.path, file.size);
        let grid = self.panels.onelake_ops.grids[1].get_or_build(sig, || {
            let set = crate::tool_dialog::ToolQuerySet {
                columns: p
                    .columns
                    .iter()
                    .map(|(name, _)| ResultColumn {
                        name: shown_name(name),
                        data_type: "nvarchar".into(),
                        nullable: true,
                    })
                    .collect(),
                rows: p
                    .rows
                    .iter()
                    .map(|row| {
                        (0..p.columns.len())
                            .map(|ix| {
                                row.get(ix)
                                    .map_or(CellValue::Null, |v| CellValue::String(shown_name(v)))
                            })
                            .collect()
                    })
                    .collect(),
            };
            crate::tool_dialog::build_result_grid(&set, cx)
        });
        let shown = p.rows.len().clamp(1, 10) as f32;
        div()
            .w_full()
            .h(px((shown + 1.5) * Theme::row_height() + Theme::scaled(16.0)))
            .when_some(grid, |d, grid| d.child(grid))
    }
}
