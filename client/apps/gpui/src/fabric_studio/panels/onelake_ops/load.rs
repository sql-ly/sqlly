//! The reads behind each view. A Fabric call and a storage call need
//! different tokens, so a view that needs both makes two rounds.

use sqlly_fabric::onelake_ops::browse::{BROWSE_PAGE_SIZE, preview};
use sqlly_fabric::onelake_ops::mirror_limits::{evaluate, parse_facts, source_check_sql};
use sqlly_fabric::onelake_ops::retention::table_retention;
use sqlly_fabric::table_health::LakehouseHealth;

#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::delta_log::LogStore as _;
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::onelake::STORAGE_SCOPE;
#[cfg(not(target_arch = "wasm32"))]
use sqlly_fabric::onelake_ops::{
    blob::BlobClient,
    browse::{DOWNLOAD_MAX_BYTES, browse_page, download, suggested_file_name},
    retention::parse_mirror_settings,
    shortcuts::test_read,
    storage::{Billing, DEFAULT_MAX_PAGES, measure_storage},
    tables_api::TableApiClient,
};

#[cfg(not(target_arch = "wasm32"))]
use super::super::alert_samples;
use super::*;

/// Decoded size accepted for one part of a mirror's definition.
#[cfg(not(target_arch = "wasm32"))]
const MAX_PART_BYTES: usize = 8 * 1024 * 1024;

fn loaded<R>(result: Result<R, Failure>) -> Load<R> {
    match result {
        Ok(v) => Load::Ready(v),
        Err(f) => Load::Failed(f),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn flat<R>(result: Result<Result<R, ApiError>, Failure>) -> Result<R, Failure> {
    match result {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(Failure::Api(e)),
        Err(f) => Err(f),
    }
}

fn no_sample_data() -> Failure {
    Failure::Api(ApiError::NotFound {
        message: String::new(),
        request_id: None,
    })
}

impl FabricStudioView {
    /// The primary action of the view on show.
    pub(super) fn run_ops_view(&mut self, cx: &mut Context<Self>) {
        let Some(item) = self.ops_item() else {
            return;
        };
        self.notice = None;
        match self.panels.onelake_ops.view {
            OpsView::Mirroring => self.check_mirror(item.key, cx),
            OpsView::Files => {
                // Try again where the user was.
                let again = self
                    .panels
                    .onelake_ops
                    .data
                    .browser
                    .as_ref()
                    .filter(|b| b.item == item.key && matches!(b.page, Load::Failed(_)))
                    .map(|b| (b.dir.clone(), b.here.clone(), b.before.clone()));
                let (dir, here, before) = again.unwrap_or_default();
                self.open_folder(item.key, dir, here, before, cx);
            }
            OpsView::Storage => self.measure_item(item, cx),
            OpsView::Shortcuts => self.list_item_shortcuts(item.key, cx),
            OpsView::Tables => self.list_item_tables(item.key, cx),
            OpsView::Retention => self.read_retention(item, cx),
            OpsView::Lifecycle => self.read_lifecycle(item.key.workspace_id, cx),
        }
        cx.notify();
    }

    fn check_mirror(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        let panel = &mut self.panels.onelake_ops;
        if let Some(Load::Ready(report)) = panel.data.mirrors.insert(key.clone(), Load::Loading) {
            panel.data.earlier_mirrors.insert(key.clone(), report);
        }
        if self.state.is_sample() {
            let report = sample::mirror_report(&key, panel.max_lag_secs, Utc::now())
                .ok_or_else(no_sample_data);
            panel.data.mirrors.insert(key, loaded(report));
            return;
        }
        self.check_live_mirror(key, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn check_live_mirror(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        let capacity = self
            .state
            .inventory
            .ready()
            .and_then(|inv| inv.workspace(&key.workspace_id))
            .and_then(|ws| ws.capacity_id.clone());
        let max_lag = self.panels.onelake_ops.max_lag_secs;
        let mirror = key.clone();
        self.with_token(
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| {
                live.client()
                    .check_mirror(&mirror, capacity.as_deref(), max_lag, Utc::now())
                    .await
            },
            move |this, result, cx| {
                let panel = &mut this.panels.onelake_ops;
                // The accepted gap may have been changed while this ran.
                let report = flat(result).map(|r| r.with_max_lag(panel.max_lag_secs));
                let lags = report.as_ref().ok().map(MirrorReport::lag_values);
                panel.data.mirrors.insert(key.clone(), loaded(report));
                if let Some(lags) = lags {
                    let samples = alert_samples::mirror_lags(&this.item_name(&key), &lags);
                    this.push_read_samples(&samples, cx);
                }
            },
        );
    }

    pub(super) fn set_max_lag(&mut self, secs: u64, cx: &mut Context<Self>) {
        let panel = &mut self.panels.onelake_ops;
        panel.max_lag_secs = secs;
        for load in panel.data.mirrors.values_mut() {
            if let Load::Ready(report) = load {
                *report = report.with_max_lag(secs);
            }
        }
        cx.notify();
    }

    /// Opens the read-only check script in a SQL tab. The user connects it
    /// to the source; nothing runs by itself.
    pub(super) fn open_limits_script(&mut self, cx: &mut Context<Self>) {
        let sql = source_check_sql(self.panels.onelake_ops.limit_source);
        cx.emit(FabricStudioEvent::OpenSqlInNewTab(sql));
    }

    /// Judges the check script's result, copied from its results grid.
    pub(super) fn check_copied_limits(&mut self, cx: &mut Context<Self>) {
        let text = if self.state.is_sample() {
            Some(sample::source_check_result())
        } else {
            cx.read_from_clipboard().and_then(|item| item.text())
        };
        let source = self.panels.onelake_ops.limit_source;
        self.panels.onelake_ops.limits_rev += 1;
        self.panels.onelake_ops.data.limits = Some(
            text.ok_or(None)
                .and_then(|text| parse_facts(&text).map_err(Some))
                .map(|facts| evaluate(source, &facts)),
        );
        cx.notify();
    }

    /// Opens one page of a folder in place of the one on show.
    pub(super) fn open_folder(
        &mut self,
        item: ResourceKey,
        dir: String,
        here: Option<String>,
        before: Vec<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        let sample_page = self.state.is_sample().then(|| {
            loaded(
                sample::folder_page(&item, &dir, BROWSE_PAGE_SIZE, here.as_deref(), Utc::now())
                    .map_err(Failure::Api),
            )
        });
        let live = sample_page.is_none();
        let panel = &mut self.panels.onelake_ops;
        panel.folder_request += 1;
        panel.data.browser = Some(Browser {
            item: item.clone(),
            dir: dir.clone(),
            page: sample_page.unwrap_or(Load::Loading),
            here: here.clone(),
            before,
            preview: None,
            saved: None,
        });
        if live {
            self.open_live_folder(item, dir, here, cx);
        }
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_live_folder(
        &mut self,
        item: ResourceKey,
        dir: String,
        here: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let request = self.panels.onelake_ops.folder_request;
        self.with_token_for_scope(
            STORAGE_SCOPE,
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| {
                browse_page(&live.onelake(item), &dir, BROWSE_PAGE_SIZE, here.as_deref()).await
            },
            move |this, result, _cx| {
                let panel = &mut this.panels.onelake_ops;
                if panel.folder_request == request
                    && let Some(browser) = panel.data.browser.as_mut()
                {
                    browser.page = loaded(flat(result));
                }
            },
        );
    }

    pub(super) fn preview_file(&mut self, file: LogEntry, cx: &mut Context<Self>) {
        let is_sample = self.state.is_sample();
        let Some(browser) = self.panels.onelake_ops.data.browser.as_mut() else {
            return;
        };
        browser.preview = Some((file.clone(), Load::Loading));
        let item = browser.item.clone();
        if is_sample {
            cx.spawn(async move |this, cx| {
                let store = sample::file_store(Utc::now());
                let result = preview(&store, &file.path, file.size).await;
                let _ = this.update(cx, |this, cx| {
                    this.finish_preview(&file.path, result.map_err(Failure::Api));
                    cx.notify();
                });
            })
            .detach();
        } else {
            self.preview_live_file(item, file, cx);
        }
        cx.notify();
    }

    fn finish_preview(&mut self, path: &str, result: Result<Option<FilePreview>, Failure>) {
        if let Some((file, load)) = self
            .panels
            .onelake_ops
            .data
            .browser
            .as_mut()
            .and_then(|b| b.preview.as_mut())
            && file.path == path
        {
            *load = loaded(result);
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn preview_live_file(&mut self, item: ResourceKey, file: LogEntry, cx: &mut Context<Self>) {
        let path = file.path.clone();
        self.with_token_for_scope(
            STORAGE_SCOPE,
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| preview(&live.onelake(item), &file.path, file.size).await,
            move |this, result, _cx| this.finish_preview(&path, flat(result)),
        );
    }

    /// Asks where to save the file, then reads it whole and writes it there.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn save_file(&mut self, file: LogEntry, cx: &mut Context<Self>) {
        if file.size > DOWNLOAD_MAX_BYTES {
            return;
        }
        let Some(item) = self
            .panels
            .onelake_ops
            .data
            .browser
            .as_ref()
            .map(|b| b.item.clone())
        else {
            return;
        };
        let generation = self.generation;
        let answer = cx.prompt_for_new_path(
            &crate::results::default_export_directory(),
            Some(&suggested_file_name(&file.path)),
        );
        cx.spawn(async move |this, cx| {
            let Some(to) = answer.await.ok().and_then(Result::ok).flatten() else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation {
                    return;
                }
                this.set_saved(&file.path, Load::Loading);
                if this.state.is_sample() {
                    this.save_sample_file(file, to, cx);
                } else {
                    this.save_live_file(item, file, to, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn set_saved(&mut self, path: &str, state: Load<String>) {
        if let Some(browser) = self.panels.onelake_ops.data.browser.as_mut() {
            browser.saved = Some((path.to_string(), state));
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save_sample_file(&mut self, file: LogEntry, to: std::path::PathBuf, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let store = sample::file_store(Utc::now());
            let result = match store.read(&file.path, None).await {
                Ok(bytes) => write_file(&to, &bytes),
                Err(e) => Err(e),
            };
            let _ = this.update(cx, |this, cx| {
                this.set_saved(&file.path, loaded(result.map_err(Failure::Api)));
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn save_live_file(
        &mut self,
        item: ResourceKey,
        file: LogEntry,
        to: std::path::PathBuf,
        cx: &mut Context<Self>,
    ) {
        let path = file.path.clone();
        self.with_token_for_scope(
            STORAGE_SCOPE,
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| {
                let bytes = download(&live.onelake(item), &file.path).await?;
                write_file(&to, &bytes)
            },
            move |this, result, _cx| this.set_saved(&path, loaded(flat(result))),
        );
    }

    /// The item's shortcuts first, so what they show is not counted as the
    /// item's own, then the listing.
    fn measure_item(&mut self, item: Item, cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        if self.state.is_sample() {
            let report = sample::storage(&item, Utc::now());
            data.storage.insert(item.key, Load::Ready(report));
            return;
        }
        data.storage.insert(item.key.clone(), Load::Loading);
        self.measure_live_item(item, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn measure_live_item(&mut self, item: Item, cx: &mut Context<Self>) {
        let key = item.key.clone();
        self.with_token(
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| live.client().list_shortcut_infos(&key).await,
            move |this, result, cx| {
                let shortcuts: Option<Vec<String>> = flat(result)
                    .ok()
                    .filter(|l| l.complete)
                    .map(|l| l.items.iter().map(ShortcutInfo::full_path).collect());
                let billing = Billing::of(&item.item_type);
                let done = item.key.clone();
                this.with_token_for_scope(
                    STORAGE_SCOPE,
                    Op::Panel(Section::OneLake),
                    cx,
                    async move |live, progress| {
                        let files = live.onelake(item.key);
                        let client =
                            BlobClient::new(files.transport, files.token, files.item.clone());
                        measure_storage(
                            &client,
                            billing,
                            shortcuts,
                            DEFAULT_MAX_PAGES,
                            Utc::now(),
                            |entries| {
                                progress.set(usize::try_from(entries).unwrap_or(usize::MAX), 0)
                            },
                        )
                        .await
                    },
                    move |this, result, _cx| {
                        let data = &mut this.panels.onelake_ops.data;
                        data.storage.insert(done, loaded(flat(result)));
                    },
                );
            },
        );
    }

    fn list_item_shortcuts(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        data.read_tests.retain(|(item, _), _| item != &key);
        if self.state.is_sample() {
            let list = sample::shortcuts(&key);
            data.shortcuts.insert(key, Load::Ready(list));
            return;
        }
        data.shortcuts.insert(key.clone(), Load::Loading);
        self.list_live_shortcuts(key, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn list_live_shortcuts(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        let item = key.clone();
        self.with_token(
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| live.client().list_shortcut_infos(&item).await,
            move |this, result, _cx| {
                let data = &mut this.panels.onelake_ops.data;
                data.shortcuts.insert(key, loaded(flat(result)));
            },
        );
    }

    /// Lists the shortcut's folder with the signed-in account.
    pub(super) fn test_shortcut(
        &mut self,
        item: ResourceKey,
        shortcut: ShortcutInfo,
        cx: &mut Context<Self>,
    ) {
        let slot = (item.clone(), shortcut.full_path());
        let tests = &mut self.panels.onelake_ops.data.read_tests;
        if self.state.is_sample() {
            let test = sample::read_test(&shortcut, Utc::now());
            tests.insert(slot, Load::Ready(test));
        } else {
            tests.insert(slot.clone(), Load::Loading);
            self.test_live_shortcut(item, shortcut, slot, cx);
        }
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn test_live_shortcut(
        &mut self,
        item: ResourceKey,
        shortcut: ShortcutInfo,
        slot: (ResourceKey, String),
        cx: &mut Context<Self>,
    ) {
        self.with_token_for_scope(
            STORAGE_SCOPE,
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| {
                test_read(&live.onelake(item), &shortcut, Utc::now()).await
            },
            move |this, result, _cx| {
                let tests = &mut this.panels.onelake_ops.data.read_tests;
                tests.insert(slot, loaded(result));
            },
        );
    }

    fn list_item_tables(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        data.table = None;
        if self.state.is_sample() {
            let list = sample::tables(&key);
            data.tables.insert(key, Load::Ready(list));
            return;
        }
        data.tables.insert(key.clone(), Load::Loading);
        self.list_live_tables(key, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn list_live_tables(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        let item = key.clone();
        self.with_token_for_scope(
            STORAGE_SCOPE,
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| {
                let files = live.onelake(item);
                TableApiClient::new(files.transport, files.token, files.item.clone())
                    .all_tables(|_, _| {})
                    .await
            },
            move |this, result, _cx| {
                let data = &mut this.panels.onelake_ops.data;
                data.tables.insert(key, loaded(flat(result)));
            },
        );
    }

    /// One table as Delta or Iceberg clients see it.
    pub(super) fn open_table(
        &mut self,
        item: ResourceKey,
        table: TableRef,
        cx: &mut Context<Self>,
    ) {
        let panel = &mut self.panels.onelake_ops;
        panel.table_request += 1;
        if self.state.is_sample() {
            let now = Utc::now();
            let details = if panel.iceberg {
                sample::iceberg_table(&item, &table, now).map(TableDetails::Iceberg)
            } else {
                sample::delta_table(&item, &table, now).map(TableDetails::Delta)
            };
            let details = loaded(details.ok_or_else(no_sample_data));
            panel.data.table = Some((item, table, details));
        } else {
            panel.data.table = Some((item.clone(), table.clone(), Load::Loading));
            self.open_live_table(item, table, cx);
        }
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_live_table(&mut self, item: ResourceKey, table: TableRef, cx: &mut Context<Self>) {
        let request = self.panels.onelake_ops.table_request;
        let iceberg = self.panels.onelake_ops.iceberg;
        self.with_token_for_scope(
            STORAGE_SCOPE,
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| {
                let files = live.onelake(item);
                let client = TableApiClient::new(files.transport, files.token, files.item.clone());
                if iceberg {
                    client
                        .iceberg_table(&table.schema, &table.name)
                        .await
                        .map(TableDetails::Iceberg)
                } else {
                    client
                        .delta_table(&table.schema, &table.name)
                        .await
                        .map(TableDetails::Delta)
                }
            },
            move |this, result, _cx| {
                let panel = &mut this.panels.onelake_ops;
                if panel.table_request == request
                    && let Some((_, _, load)) = panel.data.table.as_mut()
                {
                    *load = loaded(flat(result));
                }
            },
        );
    }

    fn read_retention(&mut self, item: Item, cx: &mut Context<Self>) {
        let key = item.key.clone();
        self.panels
            .onelake_ops
            .data
            .retention
            .insert(key.clone(), Load::Loading);
        if !self.state.is_sample() {
            self.read_live_retention(item, cx);
            return;
        }
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let now = Utc::now();
            let store = sample::log_store(&key, now).unwrap_or_default();
            let health = sqlly_fabric::table_health::read_lakehouse(
                &store,
                key.clone(),
                &sqlly_fabric::delta_log::LogLimits::default(),
                sqlly_fabric::table_health::TABLE_CONCURRENCY,
                now,
                FactSource::SampleData,
                |_, _| {},
            )
            .await;
            let _ = this.update(cx, |this, cx| {
                if this.generation == generation {
                    let mirror = sample::mirror_settings(&key).map(Ok);
                    this.finish_retention(key, mirror, health.map_err(Failure::Api));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn finish_retention(
        &mut self,
        key: ResourceKey,
        mirror: Option<Result<MirrorSettings, Failure>>,
        health: Result<LakehouseHealth, Failure>,
    ) {
        let data = health.map(|health| {
            // A mirror whose setting could not be read may keep one day.
            let settings = mirror.as_ref().map(|m| match m {
                Ok(settings) => settings.clone(),
                Err(_) => MirrorSettings {
                    source_type: String::new(),
                    retention_days: None,
                    change_data_feed: None,
                    default_schema: None,
                    chosen_tables: None,
                },
            });
            RetentionData {
                tables: table_retention(&health, settings.as_ref()),
                partial: health.is_partial(),
                read_at: health.read_at,
                mirror,
            }
        });
        self.panels
            .onelake_ops
            .data
            .retention
            .insert(key, loaded(data));
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn read_live_retention(&mut self, item: Item, cx: &mut Context<Self>) {
        let key = item.key.clone();
        if item.item_type != ItemType::MirroredDatabase {
            self.read_live_logs_for_retention(key, None, cx);
            return;
        }
        let mirror = key.clone();
        self.with_token(
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| {
                let raw = live.client().get_definition(&mirror).await?;
                parse_mirror_settings(&sqlly_fabric::definition::decode_definition(
                    &raw,
                    MAX_PART_BYTES,
                ))
            },
            move |this, result, cx| {
                this.read_live_logs_for_retention(key, Some(flat(result)), cx);
            },
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn read_live_logs_for_retention(
        &mut self,
        key: ResourceKey,
        mirror: Option<Result<MirrorSettings, Failure>>,
        cx: &mut Context<Self>,
    ) {
        let item = key.clone();
        self.with_token_for_scope(
            STORAGE_SCOPE,
            Op::Panel(Section::OneLake),
            cx,
            async move |live, progress| {
                sqlly_fabric::table_health::read_lakehouse_with(
                    &live.onelake(item.clone()),
                    item,
                    &sqlly_fabric::delta_log::LogLimits::default(),
                    sqlly_fabric::table_health::TABLE_CONCURRENCY,
                    Utc::now(),
                    FactSource::DeltaLog,
                    |done, total| progress.set(done, total),
                    &transport::BlockingOffload,
                )
                .await
            },
            move |this, result, _cx| this.finish_retention(key, mirror, flat(result)),
        );
    }

    fn read_lifecycle(&mut self, workspace: String, cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        if self.state.is_sample() {
            let read = LifecycleData {
                settings: sample::settings(),
                rules: Ok(sample::rules()),
            };
            data.lifecycle.insert(workspace, Load::Ready(read));
            return;
        }
        data.lifecycle.insert(workspace.clone(), Load::Loading);
        self.read_live_lifecycle(workspace, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn read_live_lifecycle(&mut self, workspace: String, cx: &mut Context<Self>) {
        let id = workspace.clone();
        self.with_token(
            Op::Panel(Section::OneLake),
            cx,
            async move |live, _progress| {
                let client = live.client();
                let settings = client.onelake_settings(&id).await?;
                let rules = client.lifecycle_rules(&id).await;
                Ok::<_, ApiError>(LifecycleData { settings, rules })
            },
            move |this, result, _cx| {
                let data = &mut this.panels.onelake_ops.data;
                data.lifecycle.insert(workspace, loaded(flat(result)));
            },
        );
    }
}

/// The browser build shows the sample only.
#[cfg(target_arch = "wasm32")]
impl FabricStudioView {
    fn check_live_mirror(&mut self, key: ResourceKey, _cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        data.mirrors
            .insert(key, Load::Failed(Failure::NotAvailableLive));
    }

    fn open_live_folder(
        &mut self,
        _item: ResourceKey,
        _dir: String,
        _here: Option<String>,
        _cx: &mut Context<Self>,
    ) {
        if let Some(browser) = self.panels.onelake_ops.data.browser.as_mut() {
            browser.page = Load::Failed(Failure::NotAvailableLive);
        }
    }

    fn preview_live_file(&mut self, _item: ResourceKey, file: LogEntry, _cx: &mut Context<Self>) {
        self.finish_preview(&file.path, Err(Failure::NotAvailableLive));
    }

    fn measure_live_item(&mut self, item: Item, _cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        data.storage
            .insert(item.key, Load::Failed(Failure::NotAvailableLive));
    }

    fn list_live_shortcuts(&mut self, key: ResourceKey, _cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        data.shortcuts
            .insert(key, Load::Failed(Failure::NotAvailableLive));
    }

    fn test_live_shortcut(
        &mut self,
        _item: ResourceKey,
        _shortcut: ShortcutInfo,
        slot: (ResourceKey, String),
        _cx: &mut Context<Self>,
    ) {
        let tests = &mut self.panels.onelake_ops.data.read_tests;
        tests.insert(slot, Load::Failed(Failure::NotAvailableLive));
    }

    fn list_live_tables(&mut self, key: ResourceKey, _cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        data.tables
            .insert(key, Load::Failed(Failure::NotAvailableLive));
    }

    fn open_live_table(&mut self, _item: ResourceKey, _table: TableRef, _cx: &mut Context<Self>) {
        if let Some((_, _, load)) = self.panels.onelake_ops.data.table.as_mut() {
            *load = Load::Failed(Failure::NotAvailableLive);
        }
    }

    fn read_live_retention(&mut self, item: Item, _cx: &mut Context<Self>) {
        self.finish_retention(item.key, None, Err(Failure::NotAvailableLive));
    }

    fn read_live_lifecycle(&mut self, workspace: String, _cx: &mut Context<Self>) {
        let data = &mut self.panels.onelake_ops.data;
        data.lifecycle
            .insert(workspace, Load::Failed(Failure::NotAvailableLive));
    }
}

/// Writes to the path the user chose in the save dialog, which already asked
/// about replacing a file. Returns the path to show.
#[cfg(not(target_arch = "wasm32"))]
fn write_file(to: &std::path::Path, bytes: &[u8]) -> Result<String, ApiError> {
    std::fs::write(to, bytes)
        .map(|()| to.display().to_string())
        .map_err(|e| ApiError::Transport(format!("{}: {e}", to.display())))
}
