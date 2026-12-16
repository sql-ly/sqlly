//! State and actions for model-driven media search, the remote-media policy
//! and audio/video timing columns. Search runs only through the encoder the
//! user configured in Settings ▸ AI ▸ On device (read by
//! [`MediaExplorerView::reload_encoder_settings`]) or one a host set with
//! [`MediaExplorerView::set_multimodal_encoder`]; the panel never picks a
//! model, and with none configured it says so and links to the setting.

use sqlly_retrieval::CorpusEmbeddingRef;
use sqlly_services::media_lab::{
    HttpEncoderConfigError, HttpEncoderSettings, HttpMultimodalEncoder, MAX_GALLERY_LIMIT,
    MAX_QUERY_IMAGE_BYTES, MultimodalEncoder, MultimodalSearchReport, TemporalMediaItem,
};

use crate::preferences::MediaSearchEncoderPreferences;

use super::search_model::{
    RemotePolicyDraft, SearchForm, SearchValidation, TemporalForm, compatibility_error,
};
use super::*;

/// Typed search error; localized at render time instead of caching translated
/// strings in view state.
#[derive(Debug)]
pub(super) enum SearchError {
    QueryImageEmpty,
    QueryImageTooLarge,
    Io(String),
    Compatibility(String),
    Backend(ManagementError),
}

pub(super) fn search_error_text(error: &SearchError) -> String {
    match error {
        SearchError::QueryImageEmpty => crate::localization::text("lance.media.query_image_empty"),
        SearchError::QueryImageTooLarge => crate::localization::format(
            "lance.media.query_image_too_large",
            &[("limit", &MAX_QUERY_IMAGE_BYTES.to_string())],
        ),
        SearchError::Io(message) | SearchError::Compatibility(message) => message.clone(),
        SearchError::Backend(error) => management_error_message(error),
    }
}

/// Everything the Search and Timing tabs and the remote policy add to the
/// panel.
pub(super) struct MediaExtras {
    pub encoder: Option<Arc<dyn MultimodalEncoder>>,
    /// The settings the current encoder was built from; `None` when a host
    /// set the encoder directly or nothing was read yet.
    pub encoder_settings: Option<MediaSearchEncoderPreferences>,
    /// Why the saved encoder settings could not build an encoder.
    pub encoder_issue: Option<HttpEncoderConfigError>,
    /// Background preferences read in flight.
    pub encoder_reload_task: Option<Task<()>>,
    pub search_form: SearchForm,
    pub search_validation: Option<SearchValidation>,
    /// The corpus declaration read for the last search attempt.
    pub corpus: Option<CorpusEmbeddingRef>,
    pub search_report: Option<MultimodalSearchReport>,
    pub search_error: Option<SearchError>,
    pub hits_grid: Option<Entity<SqllyDataTable>>,
    pub search_text_input: Entity<InputState>,
    pub search_k_input: Entity<InputState>,
    pub search_operation: OperationState,
    pub image_prompt: Option<Task<()>>,
    pub remote: RemotePolicyDraft,
    pub remote_error: Option<String>,
    pub remote_hosts_input: Entity<InputState>,
    pub temporal_form: TemporalForm,
    pub temporal_items: Vec<TemporalMediaItem>,
    pub temporal_grid: Option<Entity<SqllyDataTable>>,
    pub temporal_error: Option<ManagementError>,
    pub temporal_operation: OperationState,
    pub start_select: Entity<SelectState<Vec<String>>>,
    pub end_select: Entity<SelectState<Vec<String>>>,
    pub duration_select: Entity<SelectState<Vec<String>>>,
}

impl MediaExtras {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<MediaExplorerView>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Self {
        let search_form = SearchForm::new();
        let search_text_input =
            text_input(cx, window, "", Some("lance.media.search_text_placeholder"));
        let search_k_input = text_input(cx, window, &search_form.top_k, None);
        let remote_hosts_input =
            text_input(cx, window, "", Some("lance.media.remote_hosts_placeholder"));
        let start_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let end_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let duration_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        subscriptions.push(change_subscription(
            &search_text_input,
            window,
            cx,
            |this, value, _cx| {
                this.extras.search_form.text = value.to_owned();
                this.extras.search_validation = None;
            },
        ));
        subscriptions.push(change_subscription(
            &search_k_input,
            window,
            cx,
            |this, value, _cx| {
                this.extras.search_form.top_k = value.to_owned();
                this.extras.search_validation = None;
            },
        ));
        subscriptions.push(change_subscription(
            &remote_hosts_input,
            window,
            cx,
            |this, value, _cx| {
                this.extras.remote.hosts = value.to_owned();
                this.apply_remote_policy_change();
            },
        ));
        for (select, slot) in [
            (&start_select, 0usize),
            (&end_select, 1usize),
            (&duration_select, 2usize),
        ] {
            subscriptions.push(select_subscription(
                select,
                window,
                cx,
                move |this, index, _cx| {
                    let choice = index
                        .checked_sub(1)
                        .and_then(|index| this.temporal_candidates().get(index).cloned());
                    let form = &mut this.extras.temporal_form;
                    match slot {
                        0 => form.start = choice,
                        1 => form.end = choice,
                        _ => form.duration = choice,
                    }
                    this.extras.temporal_items.clear();
                    this.extras.temporal_grid = None;
                },
            ));
        }
        Self {
            encoder: None,
            encoder_settings: None,
            encoder_issue: None,
            encoder_reload_task: None,
            search_form,
            search_validation: None,
            corpus: None,
            search_report: None,
            search_error: None,
            hits_grid: None,
            search_text_input,
            search_k_input,
            search_operation: OperationState::default(),
            image_prompt: None,
            remote: RemotePolicyDraft::default(),
            remote_error: None,
            remote_hosts_input,
            temporal_form: TemporalForm::default(),
            temporal_items: Vec::new(),
            temporal_grid: None,
            temporal_error: None,
            temporal_operation: OperationState::default(),
            start_select,
            end_select,
            duration_select,
        }
    }
}

impl MediaExplorerView {
    /// Configures the encoder model search uses, or removes it. The host
    /// decides which encoders exist; the panel only checks compatibility.
    pub fn set_multimodal_encoder(
        &mut self,
        encoder: Option<Arc<dyn MultimodalEncoder>>,
        cx: &mut Context<Self>,
    ) {
        self.extras.encoder_reload_task = None;
        self.extras.encoder = encoder;
        self.extras.encoder_settings = None;
        self.extras.encoder_issue = None;
        self.extras.search_report = None;
        self.extras.hits_grid = None;
        self.extras.search_error = None;
        cx.notify();
    }

    /// Reads the encoder settings off the UI thread and rebuilds the encoder
    /// when they changed. Blank settings leave search unavailable; incomplete
    /// ones keep the reason so the Search tab can show it.
    pub fn reload_encoder_settings(&mut self, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async move { MediaSearchEncoderPreferences::load() });
        self.extras.encoder_reload_task = Some(cx.spawn(async move |this, cx| {
            let prefs = task.await;
            let _ = this.update(cx, |this, cx| {
                this.extras.encoder_reload_task = None;
                if this.closed {
                    return;
                }
                if this.apply_encoder_settings(prefs) {
                    this.extras.search_report = None;
                    this.extras.hits_grid = None;
                    this.extras.search_error = None;
                    cx.notify();
                }
            });
        }));
    }

    /// Returns whether anything changed.
    pub(super) fn apply_encoder_settings(&mut self, prefs: MediaSearchEncoderPreferences) -> bool {
        if self.extras.encoder_settings.as_ref() == Some(&prefs) {
            return false;
        }
        match encoder_from_settings(&prefs) {
            Ok(encoder) => {
                self.extras.encoder = encoder;
                self.extras.encoder_issue = None;
            }
            Err(issue) => {
                self.extras.encoder = None;
                self.extras.encoder_issue = Some(issue);
            }
        }
        self.extras.encoder_settings = Some(prefs);
        true
    }

    pub(super) fn open_encoder_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.dispatch_action(
            Box::new(crate::app::OpenSettingsAt {
                anchor: crate::preferences_ui::SettingsAnchor::media_search_encoder().id(),
            }),
            cx,
        );
    }

    /// Numeric columns that can hold seconds.
    pub(super) fn temporal_candidates(&self) -> Vec<String> {
        self.schema
            .as_ref()
            .map(|schema| {
                schema
                    .columns
                    .iter()
                    .filter(|column| {
                        schema.scalar_columns.contains(&column.name)
                            && !schema.text_columns.contains(&column.name)
                            && column.data_type != "Boolean"
                    })
                    .map(|column| column.name.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(super) fn set_remote_fetch(&mut self, allow: bool, cx: &mut Context<Self>) {
        self.extras.remote.allow_fetch = allow;
        self.apply_remote_policy_change();
        cx.notify();
    }

    /// A policy change makes the loaded gallery stale: items were fetched or
    /// blocked under the old policy.
    fn apply_remote_policy_change(&mut self) {
        self.extras.remote_error = self.extras.remote.policy().err();
        self.invalidate_gallery();
    }

    pub(super) fn choose_query_image(&mut self, cx: &mut Context<Self>) {
        self.extras.image_prompt = Some(op_host::pick_file(
            cx,
            "lance.media.query_image_prompt",
            |this, path, cx| {
                this.extras.image_prompt = None;
                if this.closed {
                    return;
                }
                this.read_query_image(path, cx);
            },
        ));
    }

    /// Reads the chosen image off the UI thread, refusing files over the
    /// query limit before reading them whole.
    fn read_query_image(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.extras.search_operation,
            move |cancellation| async move {
                let bytes =
                    op_host::read_bounded_bytes(&path, MAX_QUERY_IMAGE_BYTES as u64, &cancellation)
                        .map_err(|error| match error {
                            op_host::BoundedReadError::Cancelled => None,
                            op_host::BoundedReadError::TooLarge { .. } => {
                                Some(SearchError::QueryImageTooLarge)
                            }
                            other => Some(SearchError::Io(format!("{}: {other}", path.display()))),
                        })?;
                if bytes.is_empty() {
                    return Err(Some(SearchError::QueryImageEmpty));
                }
                let name = path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default();
                Ok((name, bytes))
            },
            |this, generation, result: Result<(String, Vec<u8>), Option<SearchError>>, cx| {
                match result {
                    Ok(image) => {
                        if !this.extras.search_operation.succeed(generation) {
                            return;
                        }
                        this.extras.search_form.image = Some(image);
                        this.extras.search_error = None;
                    }
                    Err(None) => {
                        let _ = this
                            .extras
                            .search_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(Some(error)) => {
                        if !this
                            .extras
                            .search_operation
                            .fail(generation, LanceErrorKind::Failed)
                        {
                            return;
                        }
                        this.extras.search_error = Some(error);
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn clear_query_image(&mut self, cx: &mut Context<Self>) {
        self.extras.search_form.image = None;
        cx.notify();
    }

    pub(super) fn set_network_opt_in(&mut self, opt_in: bool, cx: &mut Context<Self>) {
        self.extras.search_form.network_opt_in = opt_in;
        cx.notify();
    }

    /// Reads the corpus declaration, refuses an incompatible encoder in
    /// plain words, then searches.
    pub(super) fn search_with_model(&mut self, cx: &mut Context<Self>) {
        if self.extras.encoder.is_none()
            && self.extras.encoder_settings.is_none()
            && self.extras.encoder_reload_task.is_none()
        {
            self.reload_encoder_settings(cx);
        }
        let Some(encoder) = self.extras.encoder.clone() else {
            self.extras.search_validation = Some(SearchValidation::NoEncoder);
            cx.notify();
            return;
        };
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(schema) = self.schema.clone() else {
            return;
        };
        let vector_column = self.form.vector_column.clone();
        let dimensions = vector_column
            .as_deref()
            .and_then(|selected| {
                schema
                    .vector_columns
                    .iter()
                    .find(|column| column.path == selected)
            })
            .map_or(0, |column| column.dimensions);
        let form = self.extras.search_form.clone();
        // Validate the form before any backend call; the corpus is a
        // placeholder here and replaced once read.
        let probe = form.request(
            &self.table,
            self.version,
            vector_column.as_deref(),
            self.form.id_column.as_deref(),
            CorpusEmbeddingRef::new(encoder.declaration().model.clone(), ""),
            self.form.metric,
            None,
        );
        let mut request = match probe {
            Ok(request) => request,
            Err(error) => {
                self.extras.search_validation = Some(error);
                cx.notify();
                return;
            }
        };
        self.extras.search_validation = None;
        self.extras.search_error = None;
        let table = self.table.clone();
        let version = self.version;
        self.spawn_operation(
            |this| &mut this.extras.search_operation,
            move |cancellation| async move {
                let corpus = backend
                    .corpus_embedding(
                        &table,
                        version,
                        &request.vector_column,
                        cancellation.clone(),
                    )
                    .await?;
                if let Some(refusal) = compatibility_error(
                    encoder.declaration(),
                    &corpus,
                    request.query.modality(),
                    dimensions,
                    request.network_inference_opt_in,
                ) {
                    return Ok((corpus, Err(refusal)));
                }
                request.corpus = corpus.clone();
                let report = backend
                    .search_with_model(request, encoder, cancellation)
                    .await?;
                Ok((corpus, Ok(report)))
            },
            |this, generation, result, cx| {
                match result {
                    Ok((corpus, outcome)) => {
                        if !this.extras.search_operation.succeed(generation) {
                            return;
                        }
                        this.extras.corpus = Some(corpus);
                        match outcome {
                            Ok(report) => {
                                this.extras.hits_grid = hits_grid(&report, cx);
                                this.extras.search_report = Some(report);
                            }
                            Err(refusal) => {
                                this.extras.search_report = None;
                                this.extras.hits_grid = None;
                                this.extras.search_error =
                                    Some(SearchError::Compatibility(refusal));
                            }
                        }
                    }
                    Err(error) => {
                        let kind = lance_error_kind(&error);
                        if !this.extras.search_operation.fail(generation, kind) {
                            return;
                        }
                        this.extras.search_error = (kind != LanceErrorKind::Cancelled)
                            .then_some(SearchError::Backend(error));
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn load_temporal(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(id_column) = self.form.id_column.clone() else {
            self.validation = Some(MediaValidation::IdColumnRequired);
            cx.notify();
            return;
        };
        let limit = parse_bounded_usize(&self.form.limit, 1, MAX_GALLERY_LIMIT).unwrap_or(64);
        let offset = parse_bounded_usize(&self.form.offset, 0, usize::MAX).unwrap_or(0);
        let request =
            self.extras
                .temporal_form
                .request(&self.table, self.version, &id_column, limit, offset);
        self.extras.temporal_error = None;
        self.spawn_operation(
            |this| &mut this.extras.temporal_operation,
            move |cancellation| async move { backend.temporal(request, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(items) => {
                        if !this.extras.temporal_operation.succeed(generation) {
                            return;
                        }
                        this.extras.temporal_grid = temporal_grid(&items, cx);
                        this.extras.temporal_items = items;
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.extras.temporal_error,
                            &mut this.extras.temporal_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn sync_extra_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let candidates = self.temporal_candidates();
        let none = text("lance.media.temporal_none");
        let items: Vec<String> = std::iter::once(none)
            .chain(candidates.iter().cloned())
            .collect();
        let form = self.extras.temporal_form.clone();
        for (select, selected) in [
            (&self.extras.start_select, form.start.as_deref()),
            (&self.extras.end_select, form.end.as_deref()),
            (&self.extras.duration_select, form.duration.as_deref()),
        ] {
            let index = selected
                .and_then(|selected| candidates.iter().position(|c| c == selected))
                .map_or(0, |index| index + 1);
            sync_select(select, items.clone(), Some(index), window, cx);
        }
    }
}

pub(super) fn search_validation_text(error: SearchValidation) -> String {
    let key = match error {
        SearchValidation::NoEncoder => "lance.media.search_no_encoder",
        SearchValidation::VectorColumn => "lance.media.search_needs_vector",
        SearchValidation::IdColumn => "lance.media.search_needs_id",
        SearchValidation::QueryText => "lance.media.search_needs_text",
        SearchValidation::QueryImage => "lance.media.search_needs_image",
        SearchValidation::TopK => "lance.media.search_top_k",
    };
    text(key)
}

/// The encoder the saved settings describe: `Ok(None)` when they are blank.
pub(super) fn encoder_from_settings(
    prefs: &MediaSearchEncoderPreferences,
) -> Result<Option<Arc<dyn MultimodalEncoder>>, HttpEncoderConfigError> {
    let settings = HttpEncoderSettings {
        base_url: prefs.base_url.clone(),
        model: prefs.model.clone(),
        embedding_space: prefs.embedding_space.clone(),
        dimensions: prefs.dimensions,
    };
    if settings.is_blank() {
        return Ok(None);
    }
    let encoder = HttpMultimodalEncoder::new(&settings)?;
    Ok(Some(Arc::new(encoder)))
}

pub(super) fn encoder_issue_text(issue: &HttpEncoderConfigError) -> String {
    match issue {
        HttpEncoderConfigError::MissingUrl => text("lance.media.encoder_issue_url"),
        HttpEncoderConfigError::InvalidUrl(url) => {
            crate::localization::format("lance.media.encoder_issue_invalid_url", &[("url", url)])
        }
        HttpEncoderConfigError::MissingModel => text("lance.media.encoder_issue_model"),
        HttpEncoderConfigError::InvalidDimensions => crate::localization::format(
            "lance.media.encoder_issue_dimensions",
            &[(
                "max",
                &sqlly_services::media_lab::MAX_HTTP_ENCODER_DIMENSIONS.to_string(),
            )],
        ),
    }
}

#[cfg(test)]
mod encoder_settings_tests {
    use super::*;
    use sqlly_services::media_lab::ModelLocality;

    #[test]
    fn blank_settings_mean_no_encoder_and_partial_ones_say_what_is_missing() {
        let blank = MediaSearchEncoderPreferences::default();
        assert!(encoder_from_settings(&blank).unwrap().is_none());

        let partial = MediaSearchEncoderPreferences {
            base_url: "http://127.0.0.1:7997".into(),
            ..Default::default()
        };
        assert_eq!(
            encoder_from_settings(&partial).err(),
            Some(HttpEncoderConfigError::MissingModel)
        );

        let full = MediaSearchEncoderPreferences {
            base_url: "http://127.0.0.1:7997".into(),
            model: "openai/clip-vit-base-patch32".into(),
            embedding_space: String::new(),
            dimensions: 512,
        };
        let encoder = encoder_from_settings(&full).unwrap().unwrap();
        let declaration = encoder.declaration();
        assert_eq!(declaration.locality, ModelLocality::LocalService);
        assert_eq!(declaration.model.dimensions, 512);
        assert_eq!(
            declaration.model.embedding_space.as_str(),
            "openai/clip-vit-base-patch32"
        );
    }

    #[test]
    fn every_settings_issue_has_its_own_text() {
        let texts: std::collections::BTreeSet<String> = [
            HttpEncoderConfigError::MissingUrl,
            HttpEncoderConfigError::InvalidUrl("ftp://x".into()),
            HttpEncoderConfigError::MissingModel,
            HttpEncoderConfigError::InvalidDimensions,
        ]
        .iter()
        .map(encoder_issue_text)
        .collect();
        assert_eq!(texts.len(), 4);
        assert!(texts.iter().all(|text| !text.contains("lance.media.")));
    }
}
