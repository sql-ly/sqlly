use std::collections::{BTreeMap, HashMap};

use sqlly_lance::{
    CancellationToken, DataType, DistanceMetric, FieldRef, SchemaMetadata, SearchMode,
    SearchRequest,
};

use super::model::{LanceSection, VectorInputError, parse_query_vector, parse_top_k};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanceErrorKind {
    Cancelled,
    Unsupported,
    Unknown,
    PermissionDenied,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationPhase {
    Idle,
    Running,
    CancelRequested,
    Succeeded,
    Cancelled,
    Failed,
}

#[derive(Debug)]
pub struct OperationState {
    generation: u64,
    phase: OperationPhase,
    cancellation: Option<CancellationToken>,
    closed: bool,
}

impl Default for OperationState {
    fn default() -> Self {
        Self {
            generation: 0,
            phase: OperationPhase::Idle,
            cancellation: None,
            closed: false,
        }
    }
}

impl OperationState {
    pub fn begin(&mut self) -> Option<(u64, CancellationToken)> {
        if self.closed {
            return None;
        }
        if let Some(cancellation) = self.cancellation.take() {
            cancellation.cancel();
        }
        self.generation = self.generation.wrapping_add(1);
        let cancellation = CancellationToken::new();
        self.cancellation = Some(cancellation.clone());
        self.phase = OperationPhase::Running;
        Some((self.generation, cancellation))
    }

    pub fn cancel(&mut self) -> bool {
        if self.closed || !matches!(self.phase, OperationPhase::Running) {
            return false;
        }
        if let Some(cancellation) = &self.cancellation {
            cancellation.cancel();
        }
        self.phase = OperationPhase::CancelRequested;
        true
    }

    pub fn accepts(&self, generation: u64) -> bool {
        !self.closed
            && self.generation == generation
            && matches!(
                self.phase,
                OperationPhase::Running | OperationPhase::CancelRequested
            )
    }

    pub fn succeed(&mut self, generation: u64) -> bool {
        if !self.accepts(generation) {
            return false;
        }
        self.cancellation = None;
        self.phase = OperationPhase::Succeeded;
        true
    }

    pub fn fail(&mut self, generation: u64, kind: LanceErrorKind) -> bool {
        if !self.accepts(generation) {
            return false;
        }
        self.cancellation = None;
        self.phase = if kind == LanceErrorKind::Cancelled {
            OperationPhase::Cancelled
        } else {
            OperationPhase::Failed
        };
        true
    }

    pub fn invalidate(&mut self) {
        if self.closed {
            return;
        }
        if let Some(cancellation) = self.cancellation.take() {
            cancellation.cancel();
        }
        self.generation = self.generation.wrapping_add(1);
        self.phase = OperationPhase::Idle;
    }

    pub fn close(&mut self) {
        self.closed = true;
        if let Some(cancellation) = self.cancellation.take() {
            cancellation.cancel();
        }
        if matches!(
            self.phase,
            OperationPhase::Running | OperationPhase::CancelRequested
        ) {
            self.phase = OperationPhase::CancelRequested;
        }
    }

    pub fn phase(&self) -> OperationPhase {
        self.phase
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.phase,
            OperationPhase::Running | OperationPhase::CancelRequested
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VectorEvidence {
    Candidate {
        dimensions: usize,
        element_type: String,
    },
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaFieldRow {
    pub path: String,
    pub name: String,
    pub depth: usize,
    pub full_type: String,
    pub nullable: bool,
    pub metadata: String,
    pub vector: VectorEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchVectorColumn {
    pub path: String,
    pub dimensions: usize,
}

#[derive(Debug, Clone)]
pub struct SchemaViewModel {
    pub resolved_version: u64,
    pub fields: Vec<SchemaFieldRow>,
    pub search_vectors: Vec<SearchVectorColumn>,
}

impl SchemaViewModel {
    pub fn from_metadata(metadata: &SchemaMetadata) -> Self {
        let candidates: HashMap<_, _> = metadata
            .vector_candidates
            .iter()
            .map(|candidate| (candidate.path.as_str(), candidate))
            .collect();
        let mut fields = Vec::new();
        for field in metadata.arrow_schema.fields() {
            flatten_field(field, "", 0, &candidates, &mut fields);
        }
        let search_vectors = metadata
            .arrow_schema
            .fields()
            .iter()
            .filter_map(|field| match field.data_type() {
                DataType::FixedSizeList(element, dimensions)
                    if element.data_type() == &DataType::Float32 && *dimensions > 0 =>
                {
                    usize::try_from(*dimensions)
                        .ok()
                        .map(|dimensions| SearchVectorColumn {
                            path: field.name().clone(),
                            dimensions,
                        })
                }
                _ => None,
            })
            .collect();
        Self {
            resolved_version: metadata.resolved_version,
            fields,
            search_vectors,
        }
    }
}

fn flatten_field(
    field: &FieldRef,
    parent: &str,
    depth: usize,
    candidates: &HashMap<&str, &sqlly_lance::VectorColumn>,
    output: &mut Vec<SchemaFieldRow>,
) {
    let path = if parent.is_empty() {
        field.name().clone()
    } else {
        format!("{parent}.{}", field.name())
    };
    let vector = candidates
        .get(path.as_str())
        .map_or(VectorEvidence::Unknown, |candidate| {
            VectorEvidence::Candidate {
                dimensions: candidate.dimensions,
                element_type: candidate.element_type.to_string(),
            }
        });
    output.push(SchemaFieldRow {
        path,
        name: field.name().clone(),
        depth,
        full_type: readable_type(field.data_type()),
        nullable: field.is_nullable(),
        metadata: metadata_text(field.metadata()),
        vector,
    });
    match field.data_type() {
        DataType::Struct(children) => {
            let parent = output.last().expect("field was pushed").path.clone();
            for child in children {
                flatten_field(child, &parent, depth + 1, candidates, output);
            }
        }
        DataType::List(child)
        | DataType::LargeList(child)
        | DataType::FixedSizeList(child, _)
        | DataType::Map(child, _) => {
            let parent = output.last().expect("field was pushed").path.clone();
            flatten_field(child, &parent, depth + 1, candidates, output);
        }
        _ => {}
    }
}

/// A compact type name for the schema grid. Arrow's own `Display` spells
/// out every child `Field` of a list (name, nullability, metadata), so a
/// vector column read `FixedSizeList(Field { name: "item", … }, 8)` and the
/// dimension fell off the end of the cell.
pub(crate) fn readable_type(data_type: &DataType) -> String {
    match data_type {
        DataType::FixedSizeList(child, size) => {
            format!(
                "FixedSizeList<{}, {size}>",
                readable_type(child.data_type())
            )
        }
        DataType::List(child) => format!("List<{}>", readable_type(child.data_type())),
        DataType::LargeList(child) => {
            format!("LargeList<{}>", readable_type(child.data_type()))
        }
        DataType::Struct(children) => format!("Struct ({} fields)", children.len()),
        DataType::Map(entries, _) => match entries.data_type() {
            DataType::Struct(kv) if kv.len() == 2 => format!(
                "Map<{}, {}>",
                readable_type(kv[0].data_type()),
                readable_type(kv[1].data_type())
            ),
            _ => "Map".to_string(),
        },
        other => other.to_string(),
    }
}

fn metadata_text(metadata: &HashMap<String, String>) -> String {
    if metadata.is_empty() {
        return String::new();
    }
    let ordered: BTreeMap<_, _> = metadata.iter().collect();
    serde_json::to_string(&ordered).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SearchValidationError {
    NoVectorColumn,
    TopK,
    Vector(VectorInputError),
}

#[derive(Debug, Clone)]
pub struct SearchFormModel {
    pub vector_json: String,
    pub top_k: String,
    pub vector_column: Option<String>,
    pub metric: DistanceMetric,
    pub mode: SearchMode,
    pub vectors: Vec<SearchVectorColumn>,
    /// The playground filter for filtered-vector and hybrid searches, with
    /// `true` for a pre-filter. `None` searches without a filter.
    pub filter: Option<(String, bool)>,
    /// A saved search's pinned dataset version; overrides the tab version.
    pub pinned_version: Option<u64>,
}

impl Default for SearchFormModel {
    fn default() -> Self {
        Self {
            vector_json: String::new(),
            top_k: "10".to_string(),
            vector_column: None,
            metric: DistanceMetric::L2,
            mode: SearchMode::Exact,
            vectors: Vec::new(),
            filter: None,
            pinned_version: None,
        }
    }
}

impl SearchFormModel {
    pub fn set_vectors(&mut self, vectors: Vec<SearchVectorColumn>) {
        self.vectors = vectors;
        if self
            .vector_column
            .as_ref()
            .is_some_and(|selected| self.vectors.iter().any(|column| &column.path == selected))
        {
            return;
        }
        self.vector_column = self.vectors.first().map(|column| column.path.clone());
    }

    pub fn expected_dimensions(&self) -> Option<usize> {
        let selected = self.vector_column.as_ref()?;
        self.vectors
            .iter()
            .find(|column| &column.path == selected)
            .map(|column| column.dimensions)
    }

    pub fn validate(
        &self,
        table: &str,
        version: Option<u64>,
    ) -> Result<SearchRequest, SearchValidationError> {
        let Some(vector_column) = self.vector_column.clone() else {
            return Err(SearchValidationError::NoVectorColumn);
        };
        let k = parse_top_k(&self.top_k).map_err(|_| SearchValidationError::TopK)?;
        let vector = parse_query_vector(&self.vector_json, self.expected_dimensions())
            .map_err(SearchValidationError::Vector)?;
        let mut request = SearchRequest::new(table, vector_column, vector);
        request.version = self.pinned_version.or(version);
        request.k = k;
        request.mode = self.mode;
        request.metric = self.metric;
        if let Some((filter, prefilter)) = &self.filter {
            request.filter = Some(filter.clone());
            request.prefilter = *prefilter;
        }
        Ok(request)
    }

    /// Top K as validated for full-text searches, which need no vector.
    pub fn top_k_value(&self) -> Result<usize, SearchValidationError> {
        parse_top_k(&self.top_k).map_err(|_| SearchValidationError::TopK)
    }
}

const LANCE_SECTIONS: [LanceSection; 17] = [
    LanceSection::Data,
    LanceSection::Overview,
    LanceSection::Schema,
    LanceSection::Indexes,
    LanceSection::Versions,
    LanceSection::Export,
    LanceSection::Search,
    LanceSection::Detective,
    LanceSection::SearchLab,
    LanceSection::IndexLab,
    LanceSection::Observatory,
    LanceSection::Media,
    LanceSection::Traces,
    LanceSection::Management,
    LanceSection::TimeMachine,
    LanceSection::Ingestion,
    LanceSection::Projects,
];

pub fn section_index(section: LanceSection) -> usize {
    LANCE_SECTIONS
        .iter()
        .position(|candidate| *candidate == section)
        .expect("every Lance section is registered")
}

pub fn section_at(index: usize) -> Option<LanceSection> {
    LANCE_SECTIONS.get(index).copied()
}

pub fn adjacent_section(section: LanceSection, forward: bool) -> LanceSection {
    let index = section_index(section);
    let next = if forward {
        (index + 1) % LANCE_SECTIONS.len()
    } else {
        (index + LANCE_SECTIONS.len() - 1) % LANCE_SECTIONS.len()
    };
    section_at(next).expect("section index is in range")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sqlly_lance::{Field, Schema, VectorColumn};

    use super::*;

    fn operation() -> OperationState {
        OperationState::default()
    }

    #[test]
    fn readable_type_keeps_the_vector_dimension_visible() {
        let item = Arc::new(Field::new("item", DataType::Float32, true));
        assert_eq!(
            readable_type(&DataType::FixedSizeList(item.clone(), 768)),
            "FixedSizeList<Float32, 768>"
        );
        assert_eq!(
            readable_type(&DataType::List(Arc::new(Field::new(
                "item",
                DataType::Utf8,
                true
            )))),
            "List<Utf8>"
        );
        assert_eq!(readable_type(&DataType::Int64), "Int64");
    }

    #[test]
    fn stale_generations_cannot_finish_a_section() {
        let mut operation = operation();
        let (first, _) = operation.begin().unwrap();
        let (second, _) = operation.begin().unwrap();
        assert_ne!(first, second);
        assert!(!operation.succeed(first));
        assert!(operation.succeed(second));
        assert_eq!(operation.phase(), OperationPhase::Succeeded);
    }

    #[test]
    fn cancellation_is_requested_then_confirmed() {
        let mut operation = operation();
        let (generation, cancellation) = operation.begin().unwrap();
        assert!(operation.cancel());
        assert!(cancellation.is_cancelled());
        assert_eq!(operation.phase(), OperationPhase::CancelRequested);
        assert!(operation.fail(generation, LanceErrorKind::Cancelled));
        assert_eq!(operation.phase(), OperationPhase::Cancelled);
        assert!(!operation.cancel());
    }

    #[test]
    fn close_cancels_and_rejects_late_completion() {
        let mut operation = operation();
        let (generation, cancellation) = operation.begin().unwrap();
        operation.close();
        assert!(cancellation.is_cancelled());
        assert!(!operation.succeed(generation));
        assert!(operation.begin().is_none());
    }

    #[test]
    fn schema_is_preorder_and_only_fixed_float_lists_are_candidates() {
        let vector = Field::new(
            "embedding",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 3),
            false,
        );
        let floats = Field::new(
            "samples",
            DataType::List(Arc::new(Field::new("item", DataType::Float32, true))),
            true,
        );
        let nested = Field::new(
            "payload",
            DataType::Struct(vec![Field::new("label", DataType::Utf8, true)].into()),
            true,
        );
        let metadata = SchemaMetadata {
            table: "chunks".into(),
            resolved_version: 8,
            arrow_schema: Arc::new(Schema::new(vec![nested, vector.clone(), floats])),
            vector_candidates: vec![VectorColumn {
                path: "embedding".into(),
                dimensions: 3,
                element_type: DataType::Float32,
                nullable: false,
                metadata: HashMap::new(),
            }],
        };
        let model = SchemaViewModel::from_metadata(&metadata);
        let paths: Vec<_> = model
            .fields
            .iter()
            .map(|field| field.path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "payload",
                "payload.label",
                "embedding",
                "embedding.item",
                "samples",
                "samples.item"
            ]
        );
        assert_eq!(
            model.fields[2].vector,
            VectorEvidence::Candidate {
                dimensions: 3,
                element_type: "Float32".into()
            }
        );
        assert_eq!(model.fields[4].vector, VectorEvidence::Unknown);
        assert_eq!(model.search_vectors.len(), 1);
        assert_eq!(model.search_vectors[0].dimensions, 3);
    }

    #[test]
    fn search_validation_uses_selected_dimensions_and_native_request_fields() {
        let mut form = SearchFormModel {
            vector_json: "[1, 2, 3]".into(),
            top_k: "25".into(),
            metric: DistanceMetric::Cosine,
            mode: SearchMode::Approximate,
            ..Default::default()
        };
        form.set_vectors(vec![SearchVectorColumn {
            path: "embedding".into(),
            dimensions: 3,
        }]);
        let request = form.validate("chunks", Some(4)).unwrap();
        assert_eq!(request.table, "chunks");
        assert_eq!(request.version, Some(4));
        assert_eq!(request.vector_column, "embedding");
        assert_eq!(request.k, 25);
        assert_eq!(request.metric, DistanceMetric::Cosine);
        assert_eq!(request.mode, SearchMode::Approximate);
        form.vector_json = "[1, 2]".into();
        assert_eq!(
            form.validate("chunks", None),
            Err(SearchValidationError::Vector(
                VectorInputError::DimensionMismatch {
                    expected: 3,
                    actual: 2
                }
            ))
        );
        form.vector_json = "[1, 2, 3]".into();
        form.top_k = "1001".into();
        assert_eq!(
            form.validate("chunks", None),
            Err(SearchValidationError::TopK)
        );
        assert_eq!(form.top_k_value(), Err(SearchValidationError::TopK));
        form.top_k = "5".into();
        assert_eq!(form.top_k_value(), Ok(5));
    }

    #[test]
    fn search_validation_carries_the_playground_filter_and_pinned_version() {
        let mut form = SearchFormModel {
            vector_json: "[1, 2]".into(),
            filter: Some(("region = 'US'".into(), false)),
            pinned_version: Some(9),
            ..Default::default()
        };
        form.set_vectors(vec![SearchVectorColumn {
            path: "embedding".into(),
            dimensions: 2,
        }]);
        let request = form.validate("chunks", Some(4)).unwrap();
        assert_eq!(request.filter.as_deref(), Some("region = 'US'"));
        assert!(!request.prefilter);
        assert_eq!(request.version, Some(9));
        form.filter = None;
        form.pinned_version = None;
        let request = form.validate("chunks", Some(4)).unwrap();
        assert_eq!(request.filter, None);
        assert_eq!(request.version, Some(4));
    }

    #[test]
    fn keyboard_navigation_wraps_every_section_in_both_directions() {
        assert_eq!(
            adjacent_section(LanceSection::Data, false),
            LanceSection::Projects
        );
        assert_eq!(
            adjacent_section(LanceSection::Projects, true),
            LanceSection::Data
        );
        assert_eq!(
            adjacent_section(LanceSection::TimeMachine, true),
            LanceSection::Ingestion
        );
        assert_eq!(
            adjacent_section(LanceSection::SearchLab, true),
            LanceSection::IndexLab
        );
        assert_eq!(
            adjacent_section(LanceSection::Observatory, true),
            LanceSection::Media
        );
        // Strip order: Traces closes the Inspect group, before Change.
        assert_eq!(
            adjacent_section(LanceSection::Media, true),
            LanceSection::Traces
        );
        assert_eq!(
            adjacent_section(LanceSection::Traces, true),
            LanceSection::Management
        );
        assert_eq!(
            adjacent_section(LanceSection::Management, true),
            LanceSection::TimeMachine
        );
        assert_eq!(
            adjacent_section(LanceSection::Data, true),
            LanceSection::Overview
        );
        assert_eq!(
            adjacent_section(LanceSection::Overview, true),
            LanceSection::Schema
        );
        let grouped: Vec<_> = crate::lance::model::LanceSectionGroup::ALL
            .iter()
            .flat_map(|group| group.sections().iter().copied())
            .collect();
        assert_eq!(grouped, LANCE_SECTIONS, "Alt+arrows follow the strip");
        for section in LANCE_SECTIONS {
            let forward = adjacent_section(section, true);
            assert_eq!(
                section_index(forward),
                (section_index(section) + 1) % LANCE_SECTIONS.len()
            );
            assert_eq!(adjacent_section(forward, false), section);
        }
    }
}
