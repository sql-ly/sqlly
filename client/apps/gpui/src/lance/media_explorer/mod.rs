//! Media Similarity Explorer: a bounded gallery over image bytes that are
//! already stored in a Lance table, an exact-search neighbour panel that
//! names the relation between two items (same bytes, near duplicate,
//! neighbour), text or image search through a configured multimodal encoder,
//! segment and duration values from real columns, and a review queue of
//! duplicates, label mismatches and unreadable media. Remote URLs are only
//! fetched when the user enables it for allowlisted hosts, path columns only
//! resolve below a root the user approved, audio and video are never
//! decoded, and nothing here identifies people.

#[path = "media_explorer_model.rs"]
mod media_explorer_model;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, Hsla, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, RenderImage, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, UniformListScrollHandle, Window, div, img, prelude::*, px,
    uniform_list,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath};
use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_datatable::SqllyDataTable;
use sqlly_lance::DistanceMetric;
use sqlly_services::media_lab::{
    MediaGalleryReport, MediaItemStatus, MediaSimilarityReport, MediaSourceKind, ReviewReason,
    SimilarityRelation, build_media_review_queue, export_review_manifest_jsonl,
};

use crate::lance::theme::Theme;
use crate::tool_dialog::{ToolQuerySet, build_result_grid, selected_source_row};

use super::lab_backend::{LabSchema, NativeLabBackend, SharedMediaExplorerBackend};
use super::management::{lance_error_kind, management_error_message};
use super::management_backend::ManagementError;
use super::op_host::{self, LanceOpHost};
use super::view_model::{LanceErrorKind, OperationPhase, OperationState};
use super::view_support::{
    column, empty_text, error_text, field, metric_at, metric_index, note, note_text,
    parse_bounded_usize, resizable_pane, sanitize_filename, section_label, status_line,
    sub_tab_bar, tab_bar_status, warning_text,
};
use media_explorer_model::{
    DECODE_BATCH, FilterError, GalleryCard, GalleryFilter, MediaForm, MediaValidation, NULL_LABEL,
    NeighborRow, PreviewPlan, ReviewFilter, ReviewRow, ReviewVerdict, THUMBNAIL_EDGE,
    ThumbnailCache, UnreadableImage, av_unsupported, card_caption_layout, card_fill_width,
    card_has_status, cards, cards_per_row, decodable, decode_window, filter_items, fit_inside,
    label_candidates, label_values, names_its_role, neighbor_relation_key, neighbor_rows,
    preview_plan, relation_key, review_reason_key, review_reasons, review_rows, review_verdict,
    row_count, same_bytes_as, source_candidates, status_detail, status_key, thumbnail_size,
    undecodable_status, unreadable_image,
};

mod cards;
mod controls;
mod corrections;
pub use corrections::MediaExplorerEvent;
mod files;
mod gallery;
mod grids;
mod label_model;
mod neighbors;
mod render;
mod render_labels;
mod render_review;
mod render_search;
mod search;
mod search_model;
mod text;
use cards::*;
use controls::*;
use corrections::LabelCorrections;
use grids::*;
use render_search::{hits_grid, temporal_grid};
use search::MediaExtras;
use text::*;

fn text(key: &str) -> String {
    crate::localization::text(key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MediaSection {
    Gallery,
    Neighbors,
    Search,
    Timing,
    Review,
}

impl MediaSection {
    const ALL: [Self; 5] = [
        Self::Gallery,
        Self::Neighbors,
        Self::Search,
        Self::Timing,
        Self::Review,
    ];

    fn index(self) -> usize {
        match self {
            Self::Gallery => 0,
            Self::Neighbors => 1,
            Self::Search => 2,
            Self::Timing => 3,
            Self::Review => 4,
        }
    }

    fn at(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    fn tab_key(self) -> &'static str {
        match self {
            Self::Gallery => "lance.media.gallery_tab",
            Self::Neighbors => "lance.media.neighbors_tab",
            Self::Search => "lance.media.search_tab",
            Self::Timing => "lance.media.timing_tab",
            Self::Review => "lance.media.review_tab",
        }
    }
}

/// The gallery is a wall of thumbnails or an equivalent table; both show the
/// same items and status text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GalleryView {
    Cards,
    List,
}

#[derive(Debug)]
pub(super) enum FilterFileError {
    Read(ManagementError),
    Parse(FilterError),
    SchemaNotLoaded,
    ColumnsMissing,
}

#[derive(Debug, Default)]
struct Errors {
    load: Option<ManagementError>,
    gallery: Option<ManagementError>,
    similar: Option<ManagementError>,
    export: Option<ManagementError>,
    filter_file: Option<FilterFileError>,
}

struct DecodeBatch {
    id: String,
    image: Result<(Arc<RenderImage>, u32, u32), sqlly_core::DisplayMessage>,
}

pub struct MediaExplorerView {
    backend: Option<SharedMediaExplorerBackend>,
    /// Set when the panel opened its own read adapter. A raw Lance adapter
    /// keeps the version it opened, so after another writer moves the head
    /// the panel reopens it instead of reading the old snapshot again.
    native_profile: Option<ConnectionProfile>,
    table: String,
    version: Option<u64>,
    form: MediaForm,
    section: MediaSection,
    gallery_view: GalleryView,
    /// The configuration form stays open while editing; once a gallery is
    /// loaded it folds to a one-line summary until "Edit…" opens it again.
    form_open: bool,
    /// Whether the Review tab's "About the review queue" disclosure is open.
    review_about_open: bool,
    schema: Option<LabSchema>,
    gallery: Option<Arc<MediaGalleryReport>>,
    /// O(1) lookup from item id to index in `gallery.items`.
    gallery_index_by_id: HashMap<String, usize>,
    reasons: BTreeMap<String, Vec<ReviewReason>>,
    filter: GalleryFilter,
    label_values: Vec<String>,
    items: Vec<GalleryCard>,
    /// Bumped whenever `items` or a card's decode status changes, so
    /// `wall_row_height` can memoize line-wrapping measurements.
    items_revision: u64,
    /// Deferred decode errors per item id for the loaded gallery; kept across
    /// filter switches and resolved to the active UI language at render time.
    decode_errors: HashMap<String, sqlly_core::DisplayMessage>,
    similarity: Option<MediaSimilarityReport>,
    anchor_id: Option<String>,
    /// The list or review-queue selection when the anchor was last set, so
    /// opening Neighbors follows a newer selection but keeps an anchor
    /// picked since (a card click, a neighbour made the anchor).
    carried_id: Option<String>,
    thumbnails: HashMap<String, Arc<RenderImage>>,
    thumbnail_sizes: HashMap<String, (u32, u32)>,
    thumbnail_cache: ThumbnailCache,
    /// Ids whose pixels were decoded once for the current gallery; evicted
    /// thumbnails are not decoded again until the gallery is reloaded.
    decoded: HashSet<String>,
    decoding: HashSet<String>,
    /// Thumbnail decodes in flight. Dropping them (gallery reload, shutdown)
    /// abandons the work so stale pixels never land.
    decode_tasks: Vec<Task<()>>,
    /// The open approved-root folder dialog; a newer dialog replaces it.
    root_prompt: Option<Task<()>>,
    /// The open filter-file picker dialog; a newer dialog replaces it.
    filter_prompt: Option<Task<()>>,
    /// The open review-manifest export dialog/task; a newer export replaces it.
    export_prompt: Option<Task<()>>,
    /// Card wall layout from the last render: cards per row and the rows the
    /// virtualized list last painted. Decoding follows the painted rows.
    cards_per_row: usize,
    /// Each card's width on the last render, stretched so a row ends at the
    /// wall's right edge.
    card_width: f32,
    /// One card-wall row's height on the last render, sized to the
    /// tallest card in the gallery (see `wall_row_height`).
    card_row_height: f32,
    /// Memoized `wall_row_height` keyed on
    /// `(items_revision, card_width.to_bits(), font_size.to_bits(), chrome_revision)`.
    row_height_cache: Option<((u64, u32, u32, u64), f32)>,
    /// The card wall's measured width from the last paint; the first
    /// frame falls back to the window width.
    wall_width: Option<f32>,
    visible_rows: std::ops::Range<usize>,
    gallery_scroll: UniformListScrollHandle,
    export_path: Option<String>,
    status: Option<&'static str>,
    validation: Option<MediaValidation>,
    errors: Errors,
    neighbor_grid: Option<Entity<SqllyDataTable>>,
    review_grid: Option<Entity<SqllyDataTable>>,
    list_grid: Option<Entity<SqllyDataTable>>,
    id_select: Entity<SelectState<Vec<String>>>,
    source_select: Entity<SelectState<Vec<String>>>,
    kind_select: Entity<SelectState<Vec<String>>>,
    vector_select: Entity<SelectState<Vec<String>>>,
    label_select: Entity<SelectState<Vec<String>>>,
    expected_select: Entity<SelectState<Vec<String>>>,
    metric_select: Entity<SelectState<Vec<String>>>,
    filter_select: Entity<SelectState<Vec<String>>>,
    approved_root_input: Entity<InputState>,
    limit_input: Entity<InputState>,
    offset_input: Entity<InputState>,
    top_k_input: Entity<InputState>,
    threshold_input: Entity<InputState>,
    load_operation: OperationState,
    gallery_operation: OperationState,
    similar_operation: OperationState,
    export_operation: OperationState,
    filter_operation: OperationState,
    extras: MediaExtras,
    labels: LabelCorrections,
    controls_dirty: bool,
    syncing_controls: bool,
    focus_handle: FocusHandle,
    focus_pending: bool,
    closed: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for MediaExplorerView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl MediaExplorerView {
    /// `backend` is opened natively in the background when `None`.
    pub fn new(
        profile: ConnectionProfile,
        table: impl Into<String>,
        version: Option<u64>,
        backend: Option<SharedMediaExplorerBackend>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let form = MediaForm::default();
        let id_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let source_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let kind_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    text("lance.media.source_inline"),
                    text("lance.media.source_scoped"),
                ],
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let vector_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let label_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let expected_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let metric_select = cx.new(|cx| {
            SelectState::new(
                vec![
                    text("lance.media.metric_l2"),
                    text("lance.media.metric_cosine"),
                    text("lance.media.metric_dot"),
                ],
                Some(IndexPath::new(metric_index(form.metric))),
                window,
                cx,
            )
        });
        let filter_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let approved_root_input = text_input(
            cx,
            window,
            "",
            Some("lance.media.approved_root_placeholder"),
        );
        let limit_input = text_input(cx, window, &form.limit, None);
        let offset_input = text_input(cx, window, &form.offset, None);
        let top_k_input = text_input(cx, window, &form.top_k, None);
        let threshold_input = text_input(
            cx,
            window,
            &form.near_duplicate_threshold,
            Some("lance.media.threshold_placeholder"),
        );

        let mut subscriptions = Vec::new();
        subscriptions.push(select_subscription(
            &id_select,
            window,
            cx,
            |this, index, _cx| {
                let Some(schema) = this.schema.clone() else {
                    return;
                };
                let Some(selected) = schema.id_columns.get(index).cloned() else {
                    return;
                };
                this.form.id_column = Some(selected);
                this.labels.selection.clear();
                if this.form.source_column == this.form.id_column {
                    this.form.source_column = None;
                }
                this.controls_dirty = true;
                this.invalidate_gallery();
            },
        ));
        subscriptions.push(select_subscription(
            &source_select,
            window,
            cx,
            |this, index, _cx| {
                let Some(schema) = this.schema.clone() else {
                    return;
                };
                let sources = source_candidates(&schema);
                let Some(selected) = sources.get(index).map(|column| (*column).to_owned()) else {
                    return;
                };
                this.form.source_column = Some(selected);
                if this.form.label_column == this.form.source_column {
                    this.form.label_column = None;
                }
                this.controls_dirty = true;
                this.invalidate_gallery();
            },
        ));
        subscriptions.push(select_subscription(
            &kind_select,
            window,
            cx,
            |this, index, _cx| {
                this.form.source_kind = if index == 0 {
                    MediaSourceKind::InlineBinaryColumn
                } else {
                    MediaSourceKind::ScopedPathColumn
                };
                this.controls_dirty = true;
                this.invalidate_gallery();
            },
        ));
        subscriptions.push(select_subscription(
            &vector_select,
            window,
            cx,
            |this, index, _cx| {
                let Some(schema) = this.schema.clone() else {
                    return;
                };
                this.form.vector_column = index
                    .checked_sub(1)
                    .and_then(|index| schema.vector_columns.get(index))
                    .map(|column| column.path.clone());
                this.drop_similarity();
            },
        ));
        for (select, slot) in [(&label_select, 0usize), (&expected_select, 1usize)] {
            subscriptions.push(select_subscription(
                select,
                window,
                cx,
                move |this, index, _cx| {
                    let Some(schema) = this.schema.clone() else {
                        return;
                    };
                    let selected = index
                        .checked_sub(1)
                        .and_then(|index| this.label_options_for(&schema).get(index).cloned());
                    if slot == 0 {
                        this.form.label_column = selected;
                    } else {
                        this.form.expected_label_column = selected;
                    }
                    this.controls_dirty = true;
                    this.invalidate_gallery();
                },
            ));
        }
        subscriptions.push(select_subscription(
            &metric_select,
            window,
            cx,
            |this, index, _cx| {
                this.form.metric = metric_at(index).unwrap_or(DistanceMetric::Cosine);
                this.drop_similarity();
            },
        ));
        subscriptions.push(select_subscription(
            &filter_select,
            window,
            cx,
            |this, index, cx| {
                let filter = GalleryFilter::from_option_index(index, &this.label_values);
                this.set_filter(filter, cx);
            },
        ));
        subscriptions.push(change_subscription(
            &approved_root_input,
            window,
            cx,
            |this, value, _cx| {
                let root = value.trim().to_owned();
                this.form.approved_root = (!root.is_empty()).then_some(root);
                this.invalidate_gallery();
            },
        ));
        for (input, slot) in [(&limit_input, 0usize), (&offset_input, 1usize)] {
            subscriptions.push(change_subscription(
                input,
                window,
                cx,
                move |this, value, _cx| {
                    if slot == 0 {
                        this.form.limit = value.to_owned();
                    } else {
                        this.form.offset = value.to_owned();
                    }
                    this.invalidate_gallery();
                },
            ));
        }
        subscriptions.push(change_subscription(
            &top_k_input,
            window,
            cx,
            |this, value, _cx| {
                this.form.top_k = value.to_owned();
                this.drop_similarity();
            },
        ));
        subscriptions.push(change_subscription(
            &threshold_input,
            window,
            cx,
            |this, value, _cx| {
                this.form.near_duplicate_threshold = value.to_owned();
                this.drop_similarity();
            },
        ));
        let extras = MediaExtras::new(window, cx, &mut subscriptions);
        let labels = LabelCorrections::new(&profile, version, window, cx, &mut subscriptions);
        // Select labels and grid headers are plain strings once installed;
        // re-read them when the application language changes.
        subscriptions.push(op_host::observe_localization_changed(
            window,
            cx,
            |this, _window, cx| {
                this.relocalize(cx);
            },
        ));

        let mut this = Self {
            backend,
            native_profile: None,
            table: table.into(),
            version,
            form,
            section: MediaSection::Gallery,
            gallery_view: GalleryView::Cards,
            schema: None,
            gallery: None,
            gallery_index_by_id: HashMap::new(),
            reasons: BTreeMap::new(),
            filter: GalleryFilter::All,
            label_values: Vec::new(),
            items: Vec::new(),
            items_revision: 0,
            decode_errors: HashMap::new(),
            similarity: None,
            anchor_id: None,
            carried_id: None,
            thumbnails: HashMap::new(),
            thumbnail_sizes: HashMap::new(),
            thumbnail_cache: ThumbnailCache::default(),
            decoded: HashSet::new(),
            decoding: HashSet::new(),
            decode_tasks: Vec::new(),
            root_prompt: None,
            filter_prompt: None,
            export_prompt: None,
            cards_per_row: 1,
            card_width: Theme::scaled(THUMBNAIL_EDGE as f32 + 16.0),
            card_row_height: 0.0,
            row_height_cache: None,
            wall_width: None,
            visible_rows: 0..0,
            gallery_scroll: UniformListScrollHandle::new(),
            export_path: None,
            status: None,
            validation: None,
            errors: Errors::default(),
            neighbor_grid: None,
            review_grid: None,
            list_grid: None,
            id_select,
            source_select,
            kind_select,
            vector_select,
            label_select,
            expected_select,
            metric_select,
            filter_select,
            approved_root_input,
            limit_input,
            offset_input,
            top_k_input,
            threshold_input,
            load_operation: OperationState::default(),
            gallery_operation: OperationState::default(),
            similar_operation: OperationState::default(),
            export_operation: OperationState::default(),
            filter_operation: OperationState::default(),
            extras,
            labels,
            controls_dirty: true,
            form_open: false,
            review_about_open: false,
            syncing_controls: false,
            focus_handle: cx.focus_handle(),
            focus_pending: true,
            closed: false,
            _subscriptions: subscriptions,
        };
        if this.backend.is_none() {
            this.native_profile = Some(profile.clone());
            this.open_native_backend(profile, cx);
        } else {
            this.load(cx);
        }
        this
    }

    /// Reloads the schema and whatever the panel had cached against it.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        let cancelled = op_host::cancel_all(&mut [
            &mut self.load_operation,
            &mut self.gallery_operation,
            &mut self.similar_operation,
            &mut self.export_operation,
            &mut self.filter_operation,
            &mut self.extras.search_operation,
            &mut self.extras.temporal_operation,
            &mut self.labels.preview_operation,
            &mut self.labels.commit_operation,
            &mut self.labels.filter_export_operation,
        ]);
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.decode_tasks.clear();
        self.root_prompt = None;
        self.filter_prompt = None;
        self.export_prompt = None;
        self.extras.image_prompt = None;
        self.extras.encoder_reload_task = None;
        op_host::close_all(&mut [
            &mut self.load_operation,
            &mut self.gallery_operation,
            &mut self.similar_operation,
            &mut self.export_operation,
            &mut self.filter_operation,
            &mut self.extras.search_operation,
            &mut self.extras.temporal_operation,
            &mut self.labels.preview_operation,
            &mut self.labels.commit_operation,
            &mut self.labels.filter_export_operation,
        ]);
    }

    /// The dataset moved under the panel: the gallery is stale and is
    /// dropped, then the schema is reloaded.
    pub fn observe_head(&mut self, new_version: u64, cx: &mut Context<Self>) {
        self.load_operation.invalidate();
        self.gallery_operation.invalidate();
        self.similar_operation.invalidate();
        self.export_operation.invalidate();
        self.filter_operation.invalidate();
        self.extras.search_operation.invalidate();
        self.extras.temporal_operation.invalidate();
        self.labels.preview_operation.invalidate();
        self.labels.commit_operation.invalidate();
        self.labels.filter_export_operation.invalidate();
        self.labels.guard.observe_head(new_version);
        self.version = None;
        self.controls_dirty = true;
        self.invalidate_gallery();
        self.reload_head(cx);
    }

    /// Reloads at the current head: reopens a natively opened adapter (its
    /// snapshot would still report the old version), else reloads.
    pub(super) fn reload_head(&mut self, cx: &mut Context<Self>) {
        match self.native_profile.clone() {
            Some(profile) => self.open_native_backend(profile, cx),
            None => self.load(cx),
        }
    }

    /// Opens the native backend under the load operation, so a refresh,
    /// cancel or shutdown in the meantime discards the late handle instead of
    /// clobbering newer state.
    fn open_native_backend(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.load_operation,
            move |_cancellation| async move { NativeLabBackend::open(&profile).await },
            |this, generation, result, cx| {
                match result {
                    Ok(backend) => {
                        if !this.load_operation.succeed(generation) {
                            return;
                        }
                        this.backend = Some(Arc::new(backend));
                        this.errors.load = None;
                        this.load(cx);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.load,
                            &mut this.load_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
        );
    }

    fn relocalize(&mut self, cx: &mut Context<Self>) {
        self.controls_dirty = true;
        self.rebuild_list_grid(cx);
        self.rebuild_review_grid(cx);
        if let Some(similarity) = self.similarity.as_ref() {
            self.neighbor_grid = neighbor_grid(&neighbor_rows(&similarity.hits), cx);
        }
        if let Some(report) = self.extras.search_report.as_ref() {
            self.extras.hits_grid = hits_grid(report, cx);
        }
        if !self.extras.temporal_items.is_empty() {
            self.extras.temporal_grid = temporal_grid(&self.extras.temporal_items, cx);
        }
        if !self.labels.preview_rows.is_empty() {
            self.labels.preview_grid =
                corrections::label_preview_grid(&self.labels.preview_rows, cx);
        }
        cx.notify();
    }
}

impl MediaExplorerView {
    /// Shows inner tab `index` of the tab row (palette jump or ⌘⌥digit);
    /// `false` when the row has no such tab.
    pub fn show_tab(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let Some(section) = MediaSection::at(index) else {
            return false;
        };
        self.show_section(section, cx);
        cx.notify();
        true
    }

    /// The selected inner tab (past the end when none is).
    pub fn selected_tab(&self) -> usize {
        self.section.index()
    }

    /// How many tabs the inner tab row shows.
    pub fn tab_count() -> usize {
        MediaSection::ALL.len()
    }
}

impl Render for MediaExplorerView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_pending {
            self.focus_pending = false;
            window.focus(&self.focus_handle, cx);
        }
        self.sync_controls(window, cx);
        self.reset_label_confirmation(window, cx);
        let body = match self.section {
            MediaSection::Gallery => {
                self.render_gallery(f32::from(window.viewport_size().width), cx)
            }
            MediaSection::Neighbors => self.render_neighbors(cx),
            MediaSection::Search => self.render_search(cx),
            MediaSection::Timing => self.render_timing(cx),
            MediaSection::Review => self.render_review(cx),
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .bg(Theme::bg())
            .track_focus(&self.focus_handle)
            // Escape is bound app-wide (to the tab switcher's cancel), so
            // it reaches this view as that action, never as a key event.
            .on_action(
                cx.listener(|this, _: &crate::app::CancelTabSwitcher, _, cx| {
                    if !this.cancel_active_operation(cx) {
                        cx.propagate();
                    }
                }),
            )
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                let keystroke = &event.keystroke;
                if keystroke.key.as_str() == "enter"
                    && crate::keybindings::primary_modifier(&keystroke.modifiers)
                {
                    this.load_gallery(cx);
                    cx.stop_propagation();
                    return;
                }
                if !keystroke.modifiers.alt
                    || keystroke.modifiers.control
                    || keystroke.modifiers.platform
                    || keystroke.modifiers.shift
                {
                    return;
                }
                let forward = match keystroke.key.as_str() {
                    "right" => true,
                    "left" => false,
                    _ => return,
                };
                let count = MediaSection::ALL.len();
                let next = if forward {
                    (this.section.index() + 1) % count
                } else {
                    (this.section.index() + count - 1) % count
                };
                this.show_section(
                    MediaSection::at(next).expect("section index is in range"),
                    cx,
                );
                cx.notify();
                cx.stop_propagation();
            }))
            .child({
                let tabs = self.render_tabs(cx);
                self.render_header(tabs, cx)
            })
            .child(body)
    }
}

impl LanceOpHost for MediaExplorerView {
    fn is_closed(&self) -> bool {
        self.closed
    }
}

impl Drop for MediaExplorerView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
