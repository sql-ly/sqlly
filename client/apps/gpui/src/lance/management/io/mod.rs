//! The Convert and import tab of Lance data management: format conversion
//! with validation, media folder import, chunked imports with explicit
//! recovery, and transfer code export. It is a child panel of
//! [`super::LanceManagementView`], which forwards Escape and shutdown.

mod backend;
mod model;
mod operations;
mod render;
mod render_import;
mod text;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    AnyElement, Context, Entity, IntoElement, Render, Subscription, Task, Window, div, prelude::*,
    px,
};
use gpui_component::IndexPath;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::select::{SelectEvent, SelectState};
use sqlly_core::ConnectionProfile;
use sqlly_datatable::SqllyDataTable;
use sqlly_lance::transfer::{
    ChunkedImportReport, ConversionReport, GeneratedTransferCode, MediaManifest, PartialImport,
};

use crate::lance::theme::Theme;

use super::super::management_backend::ManagementError;
use super::super::management_model::WritePermission;
use super::super::view_model::OperationState;
use backend::{MediaImportReceipt, NativeIoBackend, ProgressCell, SharedIoBackend};
use model::{
    CODE_LANGUAGES, ChunkedForm, CodeForm, ConvertForm, DATASET_FORMATS, DiscardConfirmation,
    IMPORT_FORMATS, IoSection, IoValidation, MediaForm, RECIPE_FORMATS, dataset_format_name,
    import_format_name, language_name, recipe_format_name,
};

const PROGRESS_REPAINT: Duration = Duration::from_millis(200);

/// A media folder import, chunked import or published partial import wrote
/// a table, so the explorer should list it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TablesChanged;

impl gpui::EventEmitter<TablesChanged> for LanceIoView {}

/// Which text field a file dialog answer fills in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathField {
    ConvertSource,
    ConvertTarget,
    MediaFolder,
    ChunkedSource,
}

#[derive(Debug, Default)]
struct Inputs {
    convert_source: Option<Entity<InputState>>,
    convert_target: Option<Entity<InputState>>,
    media_folder: Option<Entity<InputState>>,
    media_table: Option<Entity<InputState>>,
    chunked_source: Option<Entity<InputState>>,
    chunked_table: Option<Entity<InputState>>,
}

struct Selects {
    convert_source_format: Entity<SelectState<Vec<String>>>,
    convert_target_format: Entity<SelectState<Vec<String>>>,
    chunked_format: Entity<SelectState<Vec<String>>>,
    code_source: Entity<SelectState<Vec<String>>>,
    code_target: Entity<SelectState<Vec<String>>>,
    code_language: Entity<SelectState<Vec<String>>>,
}

#[derive(Default)]
struct ConvertState {
    form: ConvertForm,
    report: Option<ConversionReport>,
    loss_grid: Option<Entity<SqllyDataTable>>,
    error: Option<ManagementError>,
    progress: ProgressCell,
    operation: OperationState,
}

#[derive(Default)]
struct MediaState {
    form: MediaForm,
    manifest: Option<Arc<MediaManifest>>,
    entry_grid: Option<Entity<SqllyDataTable>>,
    quarantine_grid: Option<Entity<SqllyDataTable>>,
    receipt: Option<MediaImportReceipt>,
    error: Option<ManagementError>,
    progress: ProgressCell,
    scan_operation: OperationState,
    import_operation: OperationState,
}

/// A completed partial-import recovery action, rendered in the active UI
/// language at paint time rather than caching a translated string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum RecoveryOutcome {
    Discarded(String),
    Published(PathBuf),
}

#[derive(Default)]
struct ChunkedState {
    form: ChunkedForm,
    report: Option<ChunkedImportReport>,
    reject_grid: Option<Entity<SqllyDataTable>>,
    error: Option<ManagementError>,
    progress: ProgressCell,
    operation: OperationState,
    partials: Option<Vec<PartialImport>>,
    partials_root: Option<PathBuf>,
    discard: DiscardConfirmation,
    recovery_error: Option<ManagementError>,
    /// A finished recovery action, formatted on render.
    recovery_done: Option<RecoveryOutcome>,
    list_operation: OperationState,
    action_operation: OperationState,
}

#[derive(Default)]
struct CodeState {
    form: CodeForm,
    generated: Option<GeneratedTransferCode>,
    error: Option<String>,
    saved: Option<String>,
    copied: bool,
    save_operation: OperationState,
}

pub(crate) struct LanceIoView {
    backend: SharedIoBackend,
    permission: WritePermission,
    connection_root: Option<PathBuf>,
    section: IoSection,
    convert: ConvertState,
    media: MediaState,
    chunked: ChunkedState,
    code: CodeState,
    validation: Option<IoValidation>,
    inputs: Inputs,
    selects: Selects,
    pending_paths: Vec<(PathField, PathBuf)>,
    /// The open file dialog; a newer dialog replaces it, shutdown drops it.
    path_prompt: Option<Task<()>>,
    /// Guards programmatic `set_value` calls against re-entrant `Change` events.
    syncing_inputs: bool,
    ticking: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

fn select(
    labels: Vec<String>,
    selected: usize,
    window: &mut Window,
    cx: &mut Context<LanceIoView>,
) -> Entity<SelectState<Vec<String>>> {
    cx.new(|cx| SelectState::new(labels, Some(IndexPath::new(selected)), window, cx))
}

fn selected_row(
    select: &Entity<SelectState<Vec<String>>>,
    event: &SelectEvent<Vec<String>>,
    cx: &gpui::App,
) -> Option<usize> {
    let SelectEvent::Confirm(Some(_)) = event else {
        return None;
    };
    select.read(cx).selected_index(cx).map(|index| index.row)
}

impl LanceIoView {
    pub(crate) fn new(
        profile: &ConnectionProfile,
        checkout_version: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let backend = Arc::new(NativeIoBackend::new(profile.clone(), checkout_version));
        let permission = WritePermission::from_profile(profile, checkout_version);
        Self::with_backend(backend, permission, window, cx)
    }

    fn with_backend(
        backend: SharedIoBackend,
        permission: WritePermission,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let dataset_labels = || {
            DATASET_FORMATS
                .map(dataset_format_name)
                .map(String::from)
                .to_vec()
        };
        let defaults = (
            ConvertForm::default(),
            ChunkedForm::default(),
            CodeForm::default(),
        );
        let position =
            |formats: &[_], wanted| formats.iter().position(|f| *f == wanted).unwrap_or(0);
        let selects = Selects {
            convert_source_format: select(
                dataset_labels(),
                position(&DATASET_FORMATS, defaults.0.source_format),
                window,
                cx,
            ),
            convert_target_format: select(
                dataset_labels(),
                position(&DATASET_FORMATS, defaults.0.target_format),
                window,
                cx,
            ),
            chunked_format: select(
                IMPORT_FORMATS
                    .map(import_format_name)
                    .map(String::from)
                    .to_vec(),
                IMPORT_FORMATS
                    .iter()
                    .position(|format| *format == defaults.1.format)
                    .unwrap_or(0),
                window,
                cx,
            ),
            code_source: select(
                dataset_labels(),
                position(&DATASET_FORMATS, defaults.2.source_format),
                window,
                cx,
            ),
            code_target: select(
                RECIPE_FORMATS
                    .map(recipe_format_name)
                    .map(String::from)
                    .to_vec(),
                RECIPE_FORMATS
                    .iter()
                    .position(|format| *format == defaults.2.target_format)
                    .unwrap_or(0),
                window,
                cx,
            ),
            code_language: select(
                CODE_LANGUAGES.map(language_name).map(String::from).to_vec(),
                0,
                window,
                cx,
            ),
        };
        let mut this = Self {
            connection_root: backend.connection_root(),
            backend,
            permission,
            section: IoSection::Convert,
            convert: ConvertState::default(),
            media: MediaState::default(),
            chunked: ChunkedState::default(),
            code: CodeState::default(),
            validation: None,
            inputs: Inputs::default(),
            selects,
            pending_paths: Vec::new(),
            path_prompt: None,
            syncing_inputs: false,
            ticking: false,
            closed: false,
            _subscriptions: Vec::new(),
        };
        this.build_inputs(window, cx);
        this.subscribe_selects(window, cx);
        let localization_sub = crate::lance::op_host::observe_localization_changed(
            window,
            cx,
            |this: &mut Self, _window, cx| {
                this.relocalize_grids(cx);
            },
        );
        this._subscriptions.push(localization_sub);
        this
    }

    fn relocalize_grids(&mut self, cx: &mut Context<Self>) {
        if let Some(report) = &self.convert.report {
            self.convert.loss_grid = operations::loss_grid(report, cx);
        }
        if let Some(manifest) = &self.media.manifest {
            self.media.entry_grid = operations::media_entry_grid(manifest, cx);
            self.media.quarantine_grid = operations::quarantine_grid(manifest, cx);
        }
        if let Some(report) = &self.chunked.report {
            self.chunked.reject_grid = operations::rejection_grid(report, cx);
        }
        cx.notify();
    }

    fn build_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut input =
            |key: &'static str, apply: fn(&mut Self, String), cx: &mut Context<Self>| {
                let state = cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(crate::localization::input_placeholder(window, cx, key))
                });
                let subscription = cx.subscribe_in(
                    &state,
                    window,
                    move |this, input, event: &InputEvent, _window, cx| {
                        if this.syncing_inputs {
                            return;
                        }
                        if matches!(event, InputEvent::Change) {
                            let value = input.read(cx).value().to_string();
                            apply(this, value);
                            this.validation = None;
                            cx.notify();
                        }
                    },
                );
                (state, subscription)
            };
        type ApplyText = fn(&mut LanceIoView, String);
        let fields: [(&'static str, ApplyText); 6] = [
            ("lance.io.convert_source_placeholder", |this, value| {
                this.convert.form.source = value;
                this.clear_convert_result();
            }),
            ("lance.io.convert_target_placeholder", |this, value| {
                this.convert.form.target = value;
                this.clear_convert_result();
            }),
            ("lance.io.media_folder_placeholder", |this, value| {
                this.media.form.folder = value;
                this.clear_media_scan();
            }),
            ("lance.io.media_table_placeholder", |this, value| {
                this.media.form.table = value;
                this.media.receipt = None;
            }),
            ("lance.io.chunked_source_placeholder", |this, value| {
                this.chunked.form.source = value;
                this.chunked.report = None;
                this.chunked.reject_grid = None;
            }),
            ("lance.io.chunked_table_placeholder", |this, value| {
                this.chunked.form.table = value;
                this.chunked.report = None;
            }),
        ];
        let mut states = Vec::new();
        for (key, apply) in fields {
            let (state, subscription) = input(key, apply, cx);
            self._subscriptions.push(subscription);
            states.push(state);
        }
        let mut states = states.into_iter();
        self.inputs = Inputs {
            convert_source: states.next(),
            convert_target: states.next(),
            media_folder: states.next(),
            media_table: states.next(),
            chunked_source: states.next(),
            chunked_table: states.next(),
        };
    }

    fn subscribe_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        type Apply = fn(&mut LanceIoView, usize);
        let bindings: [(Entity<SelectState<Vec<String>>>, Apply); 6] = [
            (self.selects.convert_source_format.clone(), |this, row| {
                if let Some(format) = DATASET_FORMATS.get(row) {
                    this.convert.form.source_format = *format;
                    this.clear_convert_result();
                }
            }),
            (self.selects.convert_target_format.clone(), |this, row| {
                if let Some(format) = DATASET_FORMATS.get(row) {
                    this.convert.form.target_format = *format;
                    this.clear_convert_result();
                }
            }),
            (self.selects.chunked_format.clone(), |this, row| {
                if let Some(format) = IMPORT_FORMATS.get(row) {
                    this.chunked.form.format = *format;
                    this.chunked.report = None;
                }
            }),
            (self.selects.code_source.clone(), |this, row| {
                if let Some(format) = DATASET_FORMATS.get(row) {
                    this.code.form.source_format = *format;
                    this.clear_code();
                }
            }),
            (self.selects.code_target.clone(), |this, row| {
                if let Some(format) = RECIPE_FORMATS.get(row) {
                    this.code.form.target_format = *format;
                    this.clear_code();
                }
            }),
            (self.selects.code_language.clone(), |this, row| {
                if let Some(language) = CODE_LANGUAGES.get(row) {
                    this.code.form.language = *language;
                    this.clear_code();
                }
            }),
        ];
        for (entity, apply) in bindings {
            let subscription = cx.subscribe_in(
                &entity,
                window,
                move |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                    if let Some(row) = selected_row(select, event, cx) {
                        apply(this, row);
                        this.validation = None;
                        cx.notify();
                    }
                },
            );
            self._subscriptions.push(subscription);
        }
    }

    fn clear_convert_result(&mut self) {
        self.convert.report = None;
        self.convert.loss_grid = None;
        self.convert.error = None;
    }

    fn clear_media_scan(&mut self) {
        self.media.manifest = None;
        self.media.entry_grid = None;
        self.media.quarantine_grid = None;
        self.media.receipt = None;
        self.media.error = None;
    }

    fn clear_code(&mut self) {
        self.code.generated = None;
        self.code.error = None;
        self.code.saved = None;
        self.code.copied = false;
    }

    fn operations_mut(&mut self) -> [&mut OperationState; 7] {
        [
            &mut self.convert.operation,
            &mut self.media.scan_operation,
            &mut self.media.import_operation,
            &mut self.chunked.operation,
            &mut self.chunked.list_operation,
            &mut self.chunked.action_operation,
            &mut self.code.save_operation,
        ]
    }

    fn progress_active(&self) -> bool {
        self.convert.operation.is_active()
            || self.media.scan_operation.is_active()
            || self.media.import_operation.is_active()
            || self.chunked.operation.is_active()
    }

    fn progress_snapshot(&self) -> [Option<(sqlly_lance::transfer::TransferPhase, u64, u64)>; 3] {
        let read = |cell: &ProgressCell| {
            cell.lock()
                .ok()
                .and_then(|slot| *slot)
                .map(|p| (p.phase, p.rows, p.bytes))
        };
        [
            read(&self.convert.progress),
            read(&self.media.progress),
            read(&self.chunked.progress),
        ]
    }

    /// Cancels whatever the visible section is running.
    pub(crate) fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = match self.section {
            IoSection::Convert => self.convert.operation.cancel(),
            IoSection::Media => {
                self.media.scan_operation.cancel() | self.media.import_operation.cancel()
            }
            IoSection::LargeImport => {
                self.chunked.operation.cancel()
                    | self.chunked.list_operation.cancel()
                    | self.chunked.action_operation.cancel()
            }
            IoSection::Code => self.code.save_operation.cancel(),
        };
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub(crate) fn shutdown(&mut self) {
        self.closed = true;
        self.path_prompt = None;
        let mut operations = self.operations_mut();
        super::super::op_host::close_all(&mut operations);
    }

    fn set_section(&mut self, section: IoSection, cx: &mut Context<Self>) {
        if self.section != section {
            self.section = section;
            self.validation = None;
            cx.notify();
        }
    }

    /// Repaints while a progress-emitting operation runs, notifying only when
    /// reported `(phase, rows, bytes)` actually changes.
    fn ensure_ticker(&mut self, cx: &mut Context<Self>) {
        if self.ticking || self.closed {
            return;
        }
        self.ticking = true;
        let mut last = self.progress_snapshot();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(PROGRESS_REPAINT).await;
                let keep = this
                    .update(cx, |this, cx| {
                        let active = !this.closed && this.progress_active();
                        if active {
                            let current = this.progress_snapshot();
                            if current != last {
                                last = current;
                                cx.notify();
                            }
                        } else {
                            this.ticking = false;
                        }
                        active
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    fn apply_pending_paths(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, path) in std::mem::take(&mut self.pending_paths) {
            let value = path.display().to_string();
            let input = match field {
                PathField::ConvertSource => {
                    self.convert.form.source = value.clone();
                    self.clear_convert_result();
                    self.inputs.convert_source.clone()
                }
                PathField::ConvertTarget => {
                    self.convert.form.target = value.clone();
                    self.clear_convert_result();
                    self.inputs.convert_target.clone()
                }
                PathField::MediaFolder => {
                    self.media.form.folder = value.clone();
                    self.clear_media_scan();
                    self.inputs.media_folder.clone()
                }
                PathField::ChunkedSource => {
                    self.chunked.form.source = value.clone();
                    self.chunked.report = None;
                    self.chunked.reject_grid = None;
                    self.inputs.chunked_source.clone()
                }
            };
            if let Some(input) = input {
                self.syncing_inputs = true;
                input.update(cx, |input, cx| input.set_value(value, window, cx));
                self.syncing_inputs = false;
            }
        }
    }

    /// The four tools as a segmented control at the top of the panel, not a
    /// tab row: Management's sub-tabs are already the third and last tier.
    fn render_tool_switch(&self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        let tools = crate::segmented::segmented_control(
            "lance-io-tools",
            IoSection::ALL
                .into_iter()
                .map(|section| (section, crate::localization::text(section.label_key()))),
            self.section,
            move |section, _, app| {
                this.update(app, |this, cx| this.set_section(section, cx));
            },
        );
        div()
            .flex()
            .flex_row()
            .px(px(Theme::scaled(12.0)))
            .pt(px(Theme::scaled(8.0)))
            .child(crate::lance::view_support::whole_point_segments(tools))
            .into_any_element()
    }
}

impl Render for LanceIoView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.apply_pending_paths(window, cx);
        let body = match self.section {
            IoSection::Convert => self.render_convert(cx),
            IoSection::Media => self.render_media(cx),
            IoSection::LargeImport => self.render_large_import(cx),
            IoSection::Code => self.render_code(cx),
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.render_tool_switch(cx))
            .children(self.validation.as_ref().map(|validation| {
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .child(super::super::view_support::warning_text(
                        text::validation_text(validation),
                    ))
                    .into_any_element()
            }))
            .child(body)
    }
}

impl super::LanceManagementView {
    /// The Convert and import tab body, creating its panel on first use.
    pub(super) fn render_interop(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let view = match &self.io_view {
            Some(view) => view.clone(),
            None => {
                let profile = self.profile.clone();
                let checkout = self.checkout_version;
                let view = cx.new(|cx| LanceIoView::new(&profile, checkout, window, cx));
                self._subscriptions
                    .push(cx.subscribe(&view, |_, _, _: &TablesChanged, cx| {
                        cx.emit(super::LanceManagementEvent::TablesChanged);
                    }));
                self.io_view = Some(view.clone());
                view
            }
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(view)
            .into_any_element()
    }
}

impl Drop for LanceIoView {
    fn drop(&mut self) {
        self.shutdown();
    }
}
