//! Where the Search Lab's baseline (and the Retrieval Detective's original
//! run) comes from: the latest Search-tab run, unless the user pinned the
//! one in use.

use super::search_lab_model::SearchLabTemplate;

/// Follows the Search tab: every successful search offers a new item (a lab
/// template, or the Detective's original run) and the host adopts it. The
/// Search Lab is rebuilt from a new template (its frozen experiments were
/// measured against the old baseline, so they go with it). Pinning keeps
/// the current item; newer searches wait until it is unpinned.
#[derive(Debug, Clone)]
pub struct LabBaseline<T = SearchLabTemplate> {
    current: Option<T>,
    /// The latest search offered while pinned.
    waiting: Option<T>,
    pinned: bool,
    /// Bumped whenever `current` changes, so the host rebuilds or reseeds.
    revision: u64,
}

impl<T> Default for LabBaseline<T> {
    fn default() -> Self {
        Self {
            current: None,
            waiting: None,
            pinned: false,
            revision: 0,
        }
    }
}

impl<T> LabBaseline<T> {
    pub fn template(&self) -> Option<&T> {
        self.current.as_ref()
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The current item when it changed since revision `seen`, which is
    /// then advanced; `None` when the host is already up to date.
    pub fn changed_since(&self, seen: &mut u64) -> Option<&T> {
        if *seen == self.revision {
            return None;
        }
        *seen = self.revision;
        self.current.as_ref()
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Whether a search finished after the baseline was pinned.
    pub fn has_waiting_search(&self) -> bool {
        self.waiting.is_some()
    }

    /// A search finished on the Search tab.
    pub fn offer(&mut self, item: T) {
        if self.pinned && self.current.is_some() {
            self.waiting = Some(item);
        } else {
            self.replace(Some(item));
        }
    }

    /// Unpinning adopts the search that finished while pinned, if any.
    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
        if !pinned && let Some(waiting) = self.waiting.take() {
            self.replace(Some(waiting));
        }
    }

    /// The host adopted `item` from elsewhere (not a Search-tab run): it
    /// is what a pin keeps from now on. Returns the new revision, which the
    /// host has already applied.
    pub fn adopt(&mut self, item: T) -> u64 {
        self.replace(Some(item));
        self.revision
    }

    /// The table head moved: every baseline measured the old version.
    pub fn clear(&mut self) {
        self.pinned = false;
        self.waiting = None;
        if self.current.is_some() {
            self.replace(None);
        }
    }

    fn replace(&mut self, item: Option<T>) {
        self.current = item;
        self.revision += 1;
    }
}

#[cfg(test)]
mod tests {
    use sqlly_retrieval::{
        DatasetId, DatasetRef, DatasetSelector, EmbeddingSpaceId, EvaluationSuite, JudgedQuery,
        Modality, ModelId, ModelRef, QueryId, ResolvedDataset, SearchInput, SearchIntent, SuiteId,
        VectorMetric, VectorNormalization,
    };

    use super::*;

    fn template(name: &str, vector: Vec<f64>) -> SearchLabTemplate {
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
        let config = SearchIntent::raw_vector(
            dataset,
            model,
            "embedding",
            VectorMetric::Euclidean,
            vector.clone(),
            3,
        );
        let query = JudgedQuery::new(
            QueryId::from("query"),
            DatasetId::from("dataset"),
            SearchInput::Vector(vector),
            3,
        );
        SearchLabTemplate {
            name: name.into(),
            resolved_dataset: ResolvedDataset::new(DatasetId::from("dataset"), 7),
            suite: EvaluationSuite::new(SuiteId::from("suite"), "Suite", vec![query]),
            baseline_config: config,
        }
    }

    fn current_name(baseline: &LabBaseline) -> Option<&str> {
        baseline.template().map(|template| template.name.as_str())
    }

    #[test]
    fn a_new_search_replaces_the_baseline_unless_pinned() {
        let mut baseline = LabBaseline::default();
        baseline.offer(template("first", vec![0.0, 1.0]));
        let first = baseline.revision();
        assert_eq!(current_name(&baseline), Some("first"));

        baseline.offer(template("second", vec![1.0, 0.0]));
        assert_eq!(current_name(&baseline), Some("second"));
        assert!(baseline.revision() > first, "the lab must rebuild");

        baseline.set_pinned(true);
        let pinned = baseline.revision();
        baseline.offer(template("third", vec![1.0, 1.0]));
        assert_eq!(current_name(&baseline), Some("second"));
        assert_eq!(baseline.revision(), pinned);
        assert!(baseline.has_waiting_search());

        baseline.set_pinned(false);
        assert_eq!(current_name(&baseline), Some("third"));
        assert!(baseline.revision() > pinned);
        assert!(!baseline.has_waiting_search());
    }

    #[test]
    fn unpinning_without_a_newer_search_keeps_the_lab() {
        let mut baseline = LabBaseline::default();
        baseline.offer(template("first", vec![0.0, 1.0]));
        baseline.set_pinned(true);
        let revision = baseline.revision();
        baseline.set_pinned(false);
        assert_eq!(baseline.revision(), revision);
        assert_eq!(current_name(&baseline), Some("first"));
    }

    #[test]
    fn pinning_before_any_search_still_takes_the_first_one() {
        let mut baseline = LabBaseline::default();
        baseline.set_pinned(true);
        baseline.offer(template("first", vec![0.0, 1.0]));
        assert_eq!(current_name(&baseline), Some("first"));
    }

    #[test]
    fn clearing_drops_the_baseline_and_the_pin() {
        let mut baseline = LabBaseline::default();
        baseline.offer(template("first", vec![0.0, 1.0]));
        baseline.set_pinned(true);
        baseline.offer(template("second", vec![1.0, 0.0]));
        baseline.clear();
        assert!(baseline.template().is_none());
        assert!(!baseline.is_pinned());
        assert!(!baseline.has_waiting_search());
        baseline.offer(template("third", vec![1.0, 1.0]));
        assert_eq!(current_name(&baseline), Some("third"));
    }

    /// The Detective's use: the host reseeds once per adopted search.
    #[test]
    fn changed_since_reports_each_adopted_search_once() {
        let mut follow = LabBaseline::<&str>::default();
        let mut seen = 0;
        assert_eq!(follow.changed_since(&mut seen), None);
        follow.offer("first");
        assert_eq!(follow.changed_since(&mut seen), Some(&"first"));
        assert_eq!(follow.changed_since(&mut seen), None);
        follow.set_pinned(true);
        follow.offer("second");
        assert_eq!(follow.changed_since(&mut seen), None, "pinned");
        follow.set_pinned(false);
        assert_eq!(follow.changed_since(&mut seen), Some(&"second"));

        // A run adopted from elsewhere (a regression drill-down) is what a
        // pin keeps; it is not reported back as a new search.
        seen = follow.adopt("drill-down");
        follow.set_pinned(true);
        follow.offer("third");
        assert_eq!(follow.changed_since(&mut seen), None);
        assert_eq!(follow.template(), Some(&"drill-down"));
    }
}
