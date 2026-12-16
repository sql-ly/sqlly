//! Hand-offs between the Detective and the rest of the table tab: a record
//! picked in a result grid arrives as the expected record, the Detective's
//! query goes back to Search, and the empty tabs point at the step that
//! fills them.

use sqlly_retrieval::SearchInput;

use super::*;

/// What the Detective asks its table tab to do.
#[derive(Debug, Clone, PartialEq)]
pub enum DetectiveEvent {
    /// "Open in Search": run this query on the Search tab.
    OpenInSearch(SearchHandoff),
    /// An empty Query tab's "Go to Search".
    GoToSearch,
}

/// The Detective's original query, as the Search tab's form takes it.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchHandoff {
    pub vector_column: String,
    pub vector: Vec<f32>,
    pub top_k: usize,
    pub metric: VectorMetric,
    pub execution: ExecutionMode,
}

impl SearchHandoff {
    /// The raw-vector query behind `run`; `None` for text, hybrid and
    /// similar-row runs, which the Search form cannot hold.
    pub fn from_run(run: &SearchRun) -> Option<Self> {
        let config = run.config();
        let SearchInput::Vector(vector) = &config.input else {
            return None;
        };
        Some(Self {
            vector_column: config.vector_field.clone()?,
            vector: vector.iter().map(|value| *value as f32).collect(),
            top_k: config.top_k,
            metric: config.metric.unwrap_or(VectorMetric::Euclidean),
            execution: config.execution,
        })
    }
}

impl gpui::EventEmitter<DetectiveEvent> for RetrievalDetectiveView {}

impl RetrievalDetectiveView {
    /// "Investigate in Detective" from a result or data row: `run` (the
    /// search the row came from, when there was one) becomes the original
    /// results and `expected_id` the record to explain. Opens the Query tab.
    pub fn investigate_record(
        &mut self,
        run: Option<SearchRun>,
        expected_id: String,
        id_column: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(run) = run {
            self.followed_revision = self.search_follow.adopt(run.clone());
            self.use_original_run(run, cx);
        }
        self.trace_finding = None;
        self.trace_version = None;
        self.form.expected_id = expected_id;
        self.form.id_column = id_column;
        self.section = DetectiveSection::Query;
        self.validation = None;
        self.controls_dirty = true;
        cx.notify();
    }

    /// The query "Open in Search" hands over, if the original run has one.
    pub fn search_handoff(&self) -> Option<SearchHandoff> {
        self.original_run.as_ref().and_then(SearchHandoff::from_run)
    }

    /// "Open in Search" for the original query; disabled with its reason
    /// until there is a raw-vector original run.
    pub(super) fn render_open_in_search(&self, cx: &mut Context<Self>) -> AnyElement {
        let reason = match &self.original_run {
            None => Some(crate::localization::text(
                "lance.detective.open_in_search_needs_run",
            )),
            Some(run) if SearchHandoff::from_run(run).is_none() => Some(crate::localization::text(
                "lance.detective.open_in_search_not_vector",
            )),
            Some(_) => None,
        };
        natural_width(
            ghost_disabled_because(Button::new("detective-open-in-search").ghost(), reason)
                .label(crate::localization::text(
                    "lance.detective.open_in_search_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    if let Some(handoff) = this.search_handoff() {
                        cx.emit(DetectiveEvent::OpenInSearch(handoff));
                    }
                })),
        )
    }

    /// An empty tab's one-line next step and the button that takes it.
    pub(super) fn render_next_step(
        &self,
        message_key: &'static str,
        button: Button,
        button_key: &'static str,
    ) -> AnyElement {
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(16.0)))
            .py(px(Theme::scaled(12.0)))
            .text_color(Theme::text_dim())
            .text_size(px(Theme::font_size_ratio(0.85)))
            .child(crate::localization::text(message_key))
            .child(natural_width(
                button.label(crate::localization::text(button_key)),
            ))
            .into_any_element()
    }

    /// The Query tab before any search: run one here, or go to Search.
    pub(super) fn render_query_next_step(&self, cx: &mut Context<Self>) -> AnyElement {
        self.render_next_step(
            "lance.detective.query_next_step",
            Button::new("detective-go-to-search")
                .on_click(cx.listener(|_, _, _, cx| cx.emit(DetectiveEvent::GoToSearch))),
            "lance.detective.go_to_search_button",
        )
    }

    /// The Diagnosis tab before a diagnosis: when a search or the expected
    /// record is still missing, says so with a button back to Query. Once
    /// both are there, the toolbar's Run diagnosis is the next step.
    pub(super) fn render_diagnosis_next_step(&self, cx: &mut Context<Self>) -> AnyElement {
        let message = if self.original_run.is_none() {
            "lance.detective.diagnosis_needs_run"
        } else if self.form.expected_id.trim().is_empty() {
            "lance.detective.diagnosis_needs_expected"
        } else {
            return self.render_empty("lance.detective.diagnosis_empty");
        };
        self.render_next_step(
            message,
            Button::new("detective-diagnosis-go-to-query").on_click(cx.listener(
                |this, _, _, cx| {
                    this.section = DetectiveSection::Query;
                    cx.notify();
                },
            )),
            "lance.detective.go_to_query_button",
        )
    }
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::{
        CorpusEmbeddingRef, DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, Modality,
        ModelId, ModelRef, QueryId, ResolvedDataset, RunId, RunProvenance, SearchHit, SearchIntent,
        VectorNormalization,
    };

    use super::*;

    fn run(input: Option<SearchInput>) -> SearchRun {
        let dataset = DatasetRef::new(
            DatasetId::from("dataset"),
            "connection".into(),
            "chunks",
            DatasetSelector::Version(7),
        );
        let model = ModelRef::new(
            ModelId::from("model"),
            "test",
            "model",
            "revision",
            Modality::Text,
            2,
            VectorNormalization::None,
            EmbeddingSpaceId::from("space"),
        );
        let mut config = SearchIntent::raw_vector(
            dataset,
            model.clone(),
            "embedding",
            VectorMetric::Cosine,
            vec![0.5, -1.0],
            7,
        );
        config.execution = ExecutionMode::Approximate;
        if let Some(input) = input {
            config.mode = sqlly_retrieval::SearchMode::SimilarToRow;
            config.input = input;
        }
        SearchRun::new(
            RunId::from("run"),
            QueryId::from("query"),
            config,
            ResolvedDataset::new(DatasetId::from("dataset"), 7)
                .with_corpus("embedding", CorpusEmbeddingRef::new(model, "corpus")),
            RunProvenance::FixtureDeclared {
                fixture_id: "detective-handoff".into(),
            },
            None,
            SearchOutcome::succeeded(vec![SearchHit::unranked_score("record".into())]),
            Vec::new(),
        )
        .unwrap()
    }

    #[test]
    fn open_in_search_carries_the_original_vector_query() {
        assert_eq!(
            SearchHandoff::from_run(&run(None)),
            Some(SearchHandoff {
                vector_column: "embedding".into(),
                vector: vec![0.5, -1.0],
                top_k: 7,
                metric: VectorMetric::Cosine,
                execution: ExecutionMode::Approximate,
            })
        );
        assert_eq!(
            SearchHandoff::from_run(&run(Some(SearchInput::SimilarToRow("doc-1".into())))),
            None
        );
    }

    struct NoBackend;

    #[async_trait::async_trait]
    impl DetectiveBackend for NoBackend {
        async fn search(
            &self,
            _: DetectiveSearchRequest,
            _: CancellationToken,
        ) -> BackendResult<SearchRun> {
            Err(BackendError::new(LanceErrorKind::Unsupported, "test"))
        }

        async fn diagnose(
            &self,
            _: DetectiveCase,
            _: CancellationToken,
        ) -> BackendResult<DetectiveDiagnosis> {
            Err(BackendError::new(LanceErrorKind::Unsupported, "test"))
        }

        async fn resolve_query(
            &self,
            _: DetectiveQuerySource,
            _: VectorQueryTemplate,
            _: CancellationToken,
        ) -> BackendResult<ResolvedDetectiveQuery> {
            Err(BackendError::new(LanceErrorKind::Unsupported, "test"))
        }

        async fn counterfactual(
            &self,
            _: CounterfactualRequest,
            _: CancellationToken,
        ) -> BackendResult<SearchRun> {
            Err(BackendError::new(LanceErrorKind::Unsupported, "test"))
        }
    }

    #[gpui::test]
    fn investigate_record_prefills_the_query_tab(cx: &mut gpui::TestAppContext) {
        crate::ensure_test_tokio_runtime();
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
            crate::theme::sync_component_theme(cx);
        });
        let original = run(None);
        let template = VectorQueryTemplate::from_run(&original).unwrap();
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let opened = slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let view =
                cx.new(|cx| RetrievalDetectiveView::new(Arc::new(NoBackend), template, window, cx));
            *opened.borrow_mut() = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        let view = slot.borrow().clone().unwrap();
        view.update(cx, |view, cx| {
            view.section = DetectiveSection::Counterfactual;
            view.investigate_record(Some(original.clone()), "doc-9".into(), "doc_id".into(), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert_eq!(view.section, DetectiveSection::Query);
            assert_eq!(view.form.expected_id, "doc-9");
            assert_eq!(view.form.id_column, "doc_id");
            assert_eq!(view.expected_id_input.read(cx).value().to_string(), "doc-9");
            assert!(view.original_run.is_some());
            assert_eq!(view.search_handoff().unwrap().top_k, 7);
        });
    }
}
