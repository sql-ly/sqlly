use std::collections::{BTreeMap, HashMap};

use sqlly_lance::{
    CancellationToken, DataType, DistanceMetric, FieldRef, FusionStrategy, RerankerConfig,
    RerankerProvider, SchemaMetadata, SearchMode, SearchRequest, VectorColumnDescriptor,
    VectorColumnKind,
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
    pub vector_descriptors: Vec<VectorColumnDescriptor>,
}

impl SchemaViewModel {
    pub fn from_metadata(metadata: &SchemaMetadata) -> Self {
        let descriptors = metadata.vector_column_descriptors();
        let candidates: HashMap<_, _> = descriptors
            .iter()
            .map(|descriptor| (descriptor.path.as_str(), descriptor))
            .collect();
        let mut fields = Vec::new();
        for field in metadata.arrow_schema.fields() {
            flatten_field(field, "", 0, &candidates, &mut fields);
        }
        let search_vectors = descriptors
            .iter()
            .filter(|descriptor| descriptor.dimensions > 0)
            .map(|descriptor| SearchVectorColumn {
                path: descriptor.path.clone(),
                dimensions: descriptor.dimensions,
            })
            .collect();
        Self {
            resolved_version: metadata.resolved_version,
            fields,
            search_vectors,
            vector_descriptors: descriptors,
        }
    }
}

fn flatten_field(
    field: &FieldRef,
    parent: &str,
    depth: usize,
    candidates: &HashMap<&str, &VectorColumnDescriptor>,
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
            let element_type = match candidate.kind {
                VectorColumnKind::MultiVector => {
                    format!("MultiVector<{}>", candidate.element_type)
                }
                VectorColumnKind::Binary => {
                    format!(
                        "Binary ({} bits)",
                        candidate
                            .bit_dimensions
                            .unwrap_or(candidate.dimensions.saturating_mul(8))
                    )
                }
                _ => candidate.element_type.to_string(),
            };
            VectorEvidence::Candidate {
                dimensions: candidate.dimensions,
                element_type,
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
    TuningParam(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HybridFusionKind {
    #[default]
    Rrf,
    Linear,
}

impl HybridFusionKind {
    pub const ALL: [Self; 2] = [Self::Rrf, Self::Linear];

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn index(self) -> usize {
        match self {
            Self::Rrf => 0,
            Self::Linear => 1,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RerankerKind {
    #[default]
    None,
    Cohere,
    Jina,
    Bge,
    CrossEncoder,
}

impl RerankerKind {
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::Cohere,
        Self::Jina,
        Self::Bge,
        Self::CrossEncoder,
    ];

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }

    pub fn index(self) -> usize {
        match self {
            Self::None => 0,
            Self::Cohere => 1,
            Self::Jina => 2,
            Self::Bge => 3,
            Self::CrossEncoder => 4,
        }
    }

    pub fn provider(self) -> Option<RerankerProvider> {
        match self {
            Self::None => None,
            Self::Cohere => Some(RerankerProvider::Cohere),
            Self::Jina => Some(RerankerProvider::Jina),
            Self::Bge => Some(RerankerProvider::Bge),
            Self::CrossEncoder => Some(RerankerProvider::CrossEncoder),
        }
    }

    pub fn provider_name(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::Cohere => Some("cohere"),
            Self::Jina => Some("jina"),
            Self::Bge => Some("bge"),
            Self::CrossEncoder => Some("cross_encoder"),
        }
    }

    pub fn default_endpoint(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Cohere => "https://api.cohere.com/v2/rerank",
            Self::Jina => "https://api.jina.ai/v1/rerank",
            Self::Bge => "http://127.0.0.1:8080/rerank",
            Self::CrossEncoder => "http://127.0.0.1:8080/rerank",
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Cohere => "rerank-v3.5",
            Self::Jina => "jina-reranker-v2-base-multilingual",
            Self::Bge => "BAAI/bge-reranker-v2-m3",
            Self::CrossEncoder => "cross-encoder/ms-marco-MiniLM-L-6-v2",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridFormConfig {
    pub fusion_kind: HybridFusionKind,
    pub rrf_k: String,
    pub vector_weight: String,
    pub reranker_kind: RerankerKind,
    pub reranker_endpoint: String,
    pub reranker_model: String,
    pub reranker_top_n: String,
    pub reranker_api_key: String,
}

impl Default for HybridFormConfig {
    fn default() -> Self {
        Self {
            fusion_kind: HybridFusionKind::Rrf,
            rrf_k: sqlly_lance::search_modes::DEFAULT_RRF_RANK_CONSTANT.to_string(),
            vector_weight: "0.5".to_string(),
            reranker_kind: RerankerKind::None,
            reranker_endpoint: String::new(),
            reranker_model: String::new(),
            reranker_top_n: String::new(),
            reranker_api_key: String::new(),
        }
    }
}

impl HybridFormConfig {
    pub fn fusion_strategy(&self) -> Result<FusionStrategy, SearchValidationError> {
        match self.fusion_kind {
            HybridFusionKind::Rrf => {
                let raw = self.rrf_k.trim();
                let k = if raw.is_empty() {
                    sqlly_lance::search_modes::DEFAULT_RRF_RANK_CONSTANT as f32
                } else {
                    raw.parse::<f32>().map_err(|_| {
                        SearchValidationError::TuningParam(
                            "RRF k must be a positive number".to_string(),
                        )
                    })?
                };
                if !k.is_finite() || k <= 0.0 {
                    return Err(SearchValidationError::TuningParam(
                        "RRF k must be greater than zero".to_string(),
                    ));
                }
                Ok(FusionStrategy::Rrf { k })
            }
            HybridFusionKind::Linear => {
                let raw = self.vector_weight.trim();
                let vector_weight = raw.parse::<f32>().map_err(|_| {
                    SearchValidationError::TuningParam(
                        "Vector weight must be a number between 0.0 and 1.0".to_string(),
                    )
                })?;
                if !vector_weight.is_finite() || !(0.0..=1.0).contains(&vector_weight) {
                    return Err(SearchValidationError::TuningParam(
                        "Vector weight must be between 0.0 and 1.0".to_string(),
                    ));
                }
                Ok(FusionStrategy::Linear { vector_weight })
            }
        }
    }

    pub fn reranker_config(&self) -> Result<RerankerConfig, SearchValidationError> {
        let Some(provider) = self.reranker_kind.provider() else {
            return Ok(RerankerConfig::None);
        };
        let endpoint = self.reranker_endpoint.trim().to_owned();
        if endpoint.is_empty() {
            return Err(SearchValidationError::TuningParam(
                "Reranker endpoint must not be empty".to_string(),
            ));
        }
        let model = self.reranker_model.trim().to_owned();
        if model.is_empty() {
            return Err(SearchValidationError::TuningParam(
                "Reranker model must not be empty".to_string(),
            ));
        }
        let top_n = if self.reranker_top_n.trim().is_empty() {
            None
        } else {
            let value = self.reranker_top_n.trim().parse::<usize>().map_err(|_| {
                SearchValidationError::TuningParam(
                    "Reranker top-N must be a positive integer".to_string(),
                )
            })?;
            if value == 0 {
                return Err(SearchValidationError::TuningParam(
                    "Reranker top-N must be greater than zero".to_string(),
                ));
            }
            Some(value)
        };
        let api_key = (!self.reranker_api_key.trim().is_empty())
            .then(|| self.reranker_api_key.trim().to_owned());
        Ok(RerankerConfig::Http {
            provider,
            endpoint,
            model,
            api_key,
            top_n,
        })
    }

    /// True when the user enabled Linear fusion, a non-default RRF k, or a reranker.
    pub fn uses_custom_hybrid(&self) -> bool {
        self.fusion_kind == HybridFusionKind::Linear
            || self.reranker_kind != RerankerKind::None
            || (!self.rrf_k.trim().is_empty()
                && self.rrf_k.trim()
                    != sqlly_lance::search_modes::DEFAULT_RRF_RANK_CONSTANT.to_string())
    }
}

/// Compact badge text describing a vector column's element type and dimensions.
pub fn vector_kind_badge(descriptor: &VectorColumnDescriptor) -> String {
    match descriptor.kind {
        VectorColumnKind::Float16 => format!("Float16 · {}d", descriptor.dimensions),
        VectorColumnKind::Float32 => format!("Float32 · {}d", descriptor.dimensions),
        VectorColumnKind::Float64 => format!("Float64 · {}d", descriptor.dimensions),
        VectorColumnKind::Binary => format!(
            "Binary · {} bits",
            descriptor
                .bit_dimensions
                .unwrap_or(descriptor.dimensions.saturating_mul(8))
        ),
        VectorColumnKind::MultiVector => {
            format!("Multi-Vector · {}d", descriptor.dimensions)
        }
    }
}

/// Parses a binary byte vector from JSON array (`[1, 2, 255]`), comma-separated
/// decimal or `0x` hex bytes (`0x01, 0x02, 0xff`), or a hex string (`0x0102ff` / `0102ff`).
pub fn parse_binary_vector(
    raw: &str,
    expected_bytes: Option<usize>,
) -> Result<Vec<u8>, SearchValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SearchValidationError::Vector(VectorInputError::Empty));
    }
    let bytes = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<u8>>(trimmed).map_err(|_| {
            SearchValidationError::TuningParam(
                "Binary vector must be a byte array [0..255], comma-separated bytes, or hex"
                    .to_string(),
            )
        })?
    } else if trimmed.contains(',') {
        let mut out = Vec::new();
        for part in trimmed.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            let byte = if let Some(hex) = token
                .strip_prefix("0x")
                .or_else(|| token.strip_prefix("0X"))
            {
                u8::from_str_radix(hex, 16)
            } else {
                token.parse::<u8>()
            }
            .map_err(|_| {
                SearchValidationError::TuningParam(format!(
                    "Invalid byte `{token}` (expected 0..255 or 0x00..0xff)"
                ))
            })?;
            out.push(byte);
        }
        out
    } else {
        let hex_body = trimmed
            .strip_prefix("0x")
            .or_else(|| trimmed.strip_prefix("0X"))
            .unwrap_or(trimmed);
        let compact: String = hex_body.chars().filter(|c| !c.is_whitespace()).collect();
        if compact.is_empty() || !compact.len().is_multiple_of(2) {
            return Err(SearchValidationError::TuningParam(
                "Hex binary vector must contain an even number of hex digits".to_string(),
            ));
        }
        let mut out = Vec::with_capacity(compact.len() / 2);
        for pair in compact.as_bytes().as_chunks::<2>().0 {
            let text = std::str::from_utf8(pair).map_err(|_| {
                SearchValidationError::TuningParam("Invalid UTF-8 in hex binary vector".to_string())
            })?;
            let byte = u8::from_str_radix(text, 16).map_err(|_| {
                SearchValidationError::TuningParam(format!(
                    "Invalid hex byte `{text}` in binary vector"
                ))
            })?;
            out.push(byte);
        }
        out
    };
    if bytes.is_empty() {
        return Err(SearchValidationError::Vector(VectorInputError::Empty));
    }
    if let Some(expected) = expected_bytes
        && bytes.len() != expected
    {
        return Err(SearchValidationError::Vector(
            VectorInputError::DimensionMismatch {
                expected,
                actual: bytes.len(),
            },
        ));
    }
    Ok(bytes)
}

/// Parses a full-precision Float64 vector from a JSON array (`[0.1, 0.2]`) or
/// comma-separated floats (`0.1, 0.2`).
pub fn parse_f64_vector(
    raw: &str,
    expected_dimensions: Option<usize>,
) -> Result<Vec<f64>, SearchValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SearchValidationError::Vector(VectorInputError::Empty));
    }
    let values = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<f64>>(trimmed)
            .map_err(|_| SearchValidationError::Vector(VectorInputError::MalformedJson))?
    } else {
        let mut out = Vec::new();
        for part in trimmed.split(',') {
            let token = part.trim();
            if token.is_empty() {
                continue;
            }
            let value = token.parse::<f64>().map_err(|_| {
                SearchValidationError::Vector(VectorInputError::NonNumericComponent {
                    index: out.len(),
                })
            })?;
            out.push(value);
        }
        out
    };
    if values.is_empty() {
        return Err(SearchValidationError::Vector(VectorInputError::Empty));
    }
    if let Some(index) = values.iter().position(|v| !v.is_finite()) {
        return Err(SearchValidationError::Vector(
            VectorInputError::NonFiniteComponent { index },
        ));
    }
    if let Some(expected) = expected_dimensions
        && values.len() != expected
    {
        return Err(SearchValidationError::Vector(
            VectorInputError::DimensionMismatch {
                expected,
                actual: values.len(),
            },
        ));
    }
    Ok(values)
}

/// Parses a 2D JSON matrix (`[[0.1, 0.2], [0.3, 0.4]]`) for ColBERT/MaxSim multi-vector search.
pub fn parse_multi_vector(
    raw: &str,
    expected_dimensions: Option<usize>,
) -> Result<Vec<Vec<f32>>, SearchValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(SearchValidationError::Vector(VectorInputError::Empty));
    }
    let matrix: Vec<Vec<f32>> = serde_json::from_str(trimmed).map_err(|_| {
        SearchValidationError::TuningParam(
            "Multi-vector query must be a 2D JSON matrix like [[0.1, 0.2], [0.3, 0.4]]".to_string(),
        )
    })?;
    if matrix.is_empty() {
        return Err(SearchValidationError::Vector(VectorInputError::Empty));
    }
    let row_len = expected_dimensions.unwrap_or_else(|| matrix[0].len());
    if row_len == 0 {
        return Err(SearchValidationError::Vector(VectorInputError::Empty));
    }
    for row in &matrix {
        if row.len() != row_len {
            return Err(SearchValidationError::Vector(
                VectorInputError::DimensionMismatch {
                    expected: row_len,
                    actual: row.len(),
                },
            ));
        }
        if let Some(index) = row.iter().position(|v| !v.is_finite()) {
            return Err(SearchValidationError::Vector(
                VectorInputError::NonFiniteComponent { index },
            ));
        }
    }
    Ok(matrix)
}

#[derive(Debug, Clone)]
pub struct SearchFormModel {
    pub vector_json: String,
    pub top_k: String,
    pub vector_column: Option<String>,
    pub metric: DistanceMetric,
    pub mode: SearchMode,
    pub vectors: Vec<SearchVectorColumn>,
    pub vector_descriptors: Vec<VectorColumnDescriptor>,
    last_auto_metric_column: Option<String>,
    /// The playground filter for filtered-vector and hybrid searches, with
    /// `true` for a pre-filter. `None` searches without a filter.
    pub filter: Option<(String, bool)>,
    /// A saved search's pinned dataset version; overrides the tab version.
    pub pinned_version: Option<u64>,
    pub nprobes: String,
    pub refine_factor: String,
    pub ef: String,
    pub distance_min: String,
    pub distance_max: String,
    pub fast_search: bool,
    pub hybrid: HybridFormConfig,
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
            vector_descriptors: Vec::new(),
            last_auto_metric_column: None,
            filter: None,
            pinned_version: None,
            nprobes: String::new(),
            refine_factor: String::new(),
            ef: String::new(),
            distance_min: String::new(),
            distance_max: String::new(),
            fast_search: false,
            hybrid: HybridFormConfig::default(),
        }
    }
}

fn parse_optional_positive_u32(
    raw: &str,
    name: &str,
) -> Result<Option<u32>, SearchValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value = trimmed.parse::<u32>().map_err(|_| {
        SearchValidationError::TuningParam(format!("{name} must be a positive integer"))
    })?;
    if value == 0 {
        return Err(SearchValidationError::TuningParam(format!(
            "{name} must be greater than zero"
        )));
    }
    Ok(Some(value))
}

fn parse_optional_finite_f32(raw: &str, name: &str) -> Result<Option<f32>, SearchValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let value = trimmed.parse::<f32>().map_err(|_| {
        SearchValidationError::TuningParam(format!("{name} must be a finite number"))
    })?;
    if !value.is_finite() {
        return Err(SearchValidationError::TuningParam(format!(
            "{name} must be finite"
        )));
    }
    Ok(Some(value))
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

    pub fn set_descriptors(&mut self, descriptors: Vec<VectorColumnDescriptor>) {
        self.vector_descriptors = descriptors;
    }

    pub fn selected_descriptor(&self) -> Option<&VectorColumnDescriptor> {
        let selected = self.vector_column.as_ref()?;
        self.vector_descriptors
            .iter()
            .find(|descriptor| &descriptor.path == selected)
    }

    /// Auto-selects `DistanceMetric::Hamming` once when switching to a Binary
    /// (`FixedSizeList<UInt8>`) vector column. Returns `true` if `self.metric`
    /// changed.
    pub fn sync_binary_metric_default(&mut self) -> bool {
        if self.last_auto_metric_column == self.vector_column {
            return false;
        }
        self.last_auto_metric_column = self.vector_column.clone();
        if self
            .selected_descriptor()
            .is_some_and(|descriptor| descriptor.kind == VectorColumnKind::Binary)
            && self.metric != DistanceMetric::Hamming
        {
            self.metric = DistanceMetric::Hamming;
            return true;
        }
        false
    }

    pub fn expected_dimensions(&self) -> Option<usize> {
        let selected = self.vector_column.as_ref()?;
        if let Some(descriptor) = self
            .vector_descriptors
            .iter()
            .find(|descriptor| &descriptor.path == selected)
        {
            return Some(descriptor.dimensions);
        }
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
        let expected_dims = self.expected_dimensions();
        let mut request = match self.selected_descriptor().map(|d| d.kind) {
            Some(VectorColumnKind::Binary) => {
                let bytes = parse_binary_vector(&self.vector_json, expected_dims)?;
                SearchRequest::new_binary(table, vector_column, bytes)
            }
            Some(VectorColumnKind::Float64) => {
                let vector = parse_f64_vector(&self.vector_json, expected_dims)?;
                SearchRequest::new_f64(table, vector_column, vector)
            }
            Some(VectorColumnKind::MultiVector) => {
                let matrix = parse_multi_vector(&self.vector_json, expected_dims)?;
                SearchRequest::new_multi_vector(table, vector_column, matrix)
            }
            Some(VectorColumnKind::Float16 | VectorColumnKind::Float32) | None => {
                let vector = parse_query_vector(&self.vector_json, expected_dims)
                    .map_err(SearchValidationError::Vector)?;
                SearchRequest::new(table, vector_column, vector)
            }
        };
        request.version = self.pinned_version.or(version);
        request.k = k;
        request.mode = self.mode;
        request.metric = self.metric;
        if let Some((filter, prefilter)) = &self.filter {
            request.filter = Some(filter.clone());
            request.prefilter = *prefilter;
        }
        request.nprobes = parse_optional_positive_u32(&self.nprobes, "nprobes")?;
        request.refine_factor = parse_optional_positive_u32(&self.refine_factor, "refine_factor")?;
        request.ef = parse_optional_positive_u32(&self.ef, "ef")?;
        let lower = parse_optional_finite_f32(&self.distance_min, "distance_min")?;
        let upper = parse_optional_finite_f32(&self.distance_max, "distance_max")?;
        if lower.is_some() || upper.is_some() {
            if let (Some(lo), Some(hi)) = (lower, upper)
                && lo >= hi
            {
                return Err(SearchValidationError::TuningParam(
                    "distance_min must be less than distance_max".to_string(),
                ));
            }
            request.distance_range = Some((lower, upper));
        }
        request.fast_search = self.fast_search;
        Ok(request)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn build_codegen_inputs(
        &self,
        connection_id: &str,
        table: &str,
        resolved_version: u64,
        mode: crate::lance::search_playground::PlaygroundMode,
        full_text_query: Option<&str>,
        fts_column: Option<&str>,
        rrf_k: Option<u32>,
    ) -> Result<
        (
            sqlly_retrieval::SearchConfig,
            sqlly_retrieval::ResolvedDataset,
        ),
        SearchValidationError,
    > {
        use sqlly_retrieval::{
            ConnectionId, DatasetId, DatasetRef, DatasetSelector, ExecutionMode, FilterSpec,
            FilterStage, FusionConfig, ResolvedDataset, SearchConfig, SearchInput,
            SearchMode as RetrievalMode, VectorMetric,
        };
        use std::collections::BTreeMap;

        let k = self.top_k_value()?;
        let dataset_id = DatasetId::from(format!("lance:{table}"));
        let dataset = DatasetRef::new(
            dataset_id.clone(),
            ConnectionId::from(connection_id.to_string()),
            table.to_string(),
            DatasetSelector::Version(resolved_version),
        );
        let resolved = ResolvedDataset::new(dataset_id, resolved_version);

        let (
            retrieval_mode,
            input,
            vector_field,
            metric,
            execution,
            index_params,
            fts_fields,
            fusion,
        ) = match mode {
            crate::lance::search_playground::PlaygroundMode::FullText => {
                let query = full_text_query.unwrap_or("").trim().to_string();
                if query.is_empty() {
                    return Err(SearchValidationError::TuningParam(
                        "Enter a full-text query before copying code".to_string(),
                    ));
                }
                let fts = fts_column.map(|c| vec![c.to_string()]).unwrap_or_default();
                (
                    RetrievalMode::FullText,
                    SearchInput::Text(query),
                    None,
                    None,
                    ExecutionMode::Exact,
                    BTreeMap::new(),
                    fts,
                    None,
                )
            }
            crate::lance::search_playground::PlaygroundMode::Vector
            | crate::lance::search_playground::PlaygroundMode::FilteredVector
            | crate::lance::search_playground::PlaygroundMode::Hybrid => {
                let request = self.validate(table, Some(resolved_version))?;
                let retrieval_metric = match request.metric {
                    DistanceMetric::L2 => VectorMetric::Euclidean,
                    DistanceMetric::Cosine => VectorMetric::Cosine,
                    DistanceMetric::Dot => VectorMetric::DotProduct,
                    DistanceMetric::Hamming => VectorMetric::Hamming,
                };
                let execution = match request.mode {
                    SearchMode::Exact => ExecutionMode::Exact,
                    SearchMode::Approximate => ExecutionMode::Approximate,
                };
                let mut params: BTreeMap<String, serde_json::Value> = BTreeMap::new();
                if let Some(nprobes) = request.nprobes {
                    params.insert("nprobes".to_string(), serde_json::json!(nprobes));
                }
                if let Some(refine) = request.refine_factor {
                    params.insert("refine_factor".to_string(), serde_json::json!(refine));
                }
                if let Some(ef) = request.ef {
                    params.insert("ef".to_string(), serde_json::json!(ef));
                }
                if request.fast_search {
                    params.insert("fast_search".to_string(), serde_json::json!(true));
                }
                if let Some((lo, hi)) = request.distance_range {
                    if let Some(lo) = lo {
                        params.insert("distance_lower_bound".to_string(), serde_json::json!(lo));
                    }
                    if let Some(hi) = hi {
                        params.insert("distance_upper_bound".to_string(), serde_json::json!(hi));
                    }
                }
                let vector_f64: Vec<f64> = if let Some(ref vec64) = request.vector_f64 {
                    vec64.clone()
                } else if let Some(ref bytes) = request.binary_vector {
                    bytes.iter().map(|&b| f64::from(b)).collect()
                } else if let Some(ref matrix) = request.multi_vector {
                    matrix
                        .first()
                        .map(|row| row.iter().map(|&v| f64::from(v)).collect())
                        .unwrap_or_default()
                } else {
                    request.vector.iter().map(|&v| f64::from(v)).collect()
                };
                if mode == crate::lance::search_playground::PlaygroundMode::Hybrid {
                    let text = full_text_query.unwrap_or("").trim().to_string();
                    if text.is_empty() {
                        return Err(SearchValidationError::TuningParam(
                            "Enter a full-text query for hybrid code export".to_string(),
                        ));
                    }
                    let fts = fts_column.map(|c| vec![c.to_string()]).unwrap_or_default();
                    let rank_constant = match self.hybrid.fusion_strategy()? {
                        FusionStrategy::Rrf { k } => (k.round() as u32).max(1),
                        FusionStrategy::Linear { .. } => rrf_k.unwrap_or(60).max(1),
                    };
                    (
                        RetrievalMode::Hybrid,
                        SearchInput::Hybrid {
                            text,
                            vector: Some(vector_f64),
                        },
                        Some(request.vector_column),
                        Some(retrieval_metric),
                        execution,
                        params,
                        fts,
                        Some(FusionConfig::ReciprocalRankFusion { rank_constant }),
                    )
                } else {
                    (
                        RetrievalMode::RawVector,
                        SearchInput::Vector(vector_f64),
                        Some(request.vector_column),
                        Some(retrieval_metric),
                        execution,
                        params,
                        Vec::new(),
                        None,
                    )
                }
            }
        };

        let mut config = SearchConfig::new(dataset, retrieval_mode, input, k);
        config.vector_field = vector_field;
        config.metric = metric;
        config.execution = execution;
        config.index_params = index_params;
        config.fts_fields = fts_fields;
        config.fusion = fusion;
        if mode == crate::lance::search_playground::PlaygroundMode::Hybrid {
            match self.hybrid.fusion_strategy()? {
                FusionStrategy::Rrf { .. } => {
                    config.fusion_strategy = Some(sqlly_retrieval::HybridFusionStrategy::Rrf);
                }
                FusionStrategy::Linear { vector_weight } => {
                    config.fusion_strategy = Some(sqlly_retrieval::HybridFusionStrategy::Linear);
                    config.linear_weight = Some(vector_weight);
                }
            }
            if let RerankerConfig::Http {
                endpoint,
                model,
                top_n,
                ..
            } = self.hybrid.reranker_config()?
                && let Some(provider_name) = self.hybrid.reranker_kind.provider_name()
            {
                config.reranker_metadata = Some(sqlly_retrieval::RerankerMetadata {
                    provider: provider_name.to_owned(),
                    model,
                    endpoint: Some(endpoint),
                    top_n,
                });
            }
        }
        if let Some((expr, prefilter)) = &self.filter
            && !expr.trim().is_empty()
        {
            config.filters.push(FilterSpec {
                expression: expr.clone(),
                stage: if *prefilter {
                    FilterStage::PreFilter
                } else {
                    FilterStage::PostFilter
                },
            });
        }
        Ok((config, resolved))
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

    #[test]
    fn schema_discovers_float16_float64_binary_and_multivector_columns() {
        let f16_col = Field::new(
            "vec_f16",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float16, true)), 4),
            false,
        );
        let f64_col = Field::new(
            "vec_f64",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float64, true)), 3),
            false,
        );
        let bin_col = Field::new(
            "vec_bin",
            DataType::FixedSizeList(Arc::new(Field::new("item", DataType::UInt8, true)), 2),
            false,
        );
        let multi_col = Field::new(
            "colbert",
            DataType::List(Arc::new(Field::new(
                "item",
                DataType::FixedSizeList(Arc::new(Field::new("item", DataType::Float32, true)), 2),
                true,
            ))),
            false,
        );
        let metadata = SchemaMetadata {
            table: "docs".into(),
            resolved_version: 1,
            arrow_schema: Arc::new(Schema::new(vec![f16_col, f64_col, bin_col, multi_col])),
            vector_candidates: Vec::new(),
        };
        let model = SchemaViewModel::from_metadata(&metadata);
        let kinds: Vec<_> = model
            .vector_descriptors
            .iter()
            .map(|d| (d.path.as_str(), d.kind, d.dimensions))
            .collect();
        assert_eq!(
            kinds,
            vec![
                ("vec_f16", VectorColumnKind::Float16, 4),
                ("vec_f64", VectorColumnKind::Float64, 3),
                ("vec_bin", VectorColumnKind::Binary, 2),
                ("colbert", VectorColumnKind::MultiVector, 2),
            ]
        );
        assert_eq!(model.search_vectors.len(), 4);
    }

    #[test]
    fn binary_f64_and_multivector_search_validation_builds_typed_requests() {
        let mut form = SearchFormModel::default();
        form.set_descriptors(vec![
            VectorColumnDescriptor {
                path: "vec_bin".into(),
                kind: VectorColumnKind::Binary,
                dimensions: 3,
                bit_dimensions: Some(24),
                element_type: DataType::UInt8,
                is_large_list: false,
                nullable: false,
                metadata: HashMap::new(),
            },
            VectorColumnDescriptor {
                path: "vec_f64".into(),
                kind: VectorColumnKind::Float64,
                dimensions: 2,
                bit_dimensions: None,
                element_type: DataType::Float64,
                is_large_list: false,
                nullable: false,
                metadata: HashMap::new(),
            },
            VectorColumnDescriptor {
                path: "colbert".into(),
                kind: VectorColumnKind::MultiVector,
                dimensions: 2,
                bit_dimensions: None,
                element_type: DataType::Float32,
                is_large_list: false,
                nullable: false,
                metadata: HashMap::new(),
            },
        ]);

        form.vector_column = Some("vec_bin".into());
        assert!(form.sync_binary_metric_default());
        assert_eq!(form.metric, DistanceMetric::Hamming);
        form.vector_json = "0x01, 0x0a, 255".into();
        let req = form.validate("docs", Some(1)).unwrap();
        assert_eq!(req.binary_vector, Some(vec![1, 10, 255]));
        assert_eq!(req.metric, DistanceMetric::Hamming);

        form.vector_json = "0x010aff".into();
        let req = form.validate("docs", Some(1)).unwrap();
        assert_eq!(req.binary_vector, Some(vec![1, 10, 255]));

        form.vector_column = Some("vec_f64".into());
        form.metric = DistanceMetric::Cosine;
        form.vector_json = "[0.123456789012345, -1.5]".into();
        let req = form.validate("docs", Some(1)).unwrap();
        assert_eq!(req.vector_f64, Some(vec![0.123456789012345, -1.5]));

        form.vector_column = Some("colbert".into());
        form.vector_json = "[[0.1, 0.2], [0.3, 0.4]]".into();
        let req = form.validate("docs", Some(1)).unwrap();
        assert_eq!(req.multi_vector, Some(vec![vec![0.1, 0.2], vec![0.3, 0.4]]));
    }

    #[test]
    fn hybrid_form_config_validates_fusion_and_reranker() {
        let mut cfg = HybridFormConfig::default();
        assert_eq!(
            cfg.fusion_strategy().unwrap(),
            FusionStrategy::Rrf { k: 60.0 }
        );
        assert_eq!(cfg.reranker_config().unwrap(), RerankerConfig::None);

        cfg.fusion_kind = HybridFusionKind::Linear;
        cfg.vector_weight = "0.7".into();
        assert_eq!(
            cfg.fusion_strategy().unwrap(),
            FusionStrategy::Linear { vector_weight: 0.7 }
        );
        cfg.vector_weight = "1.5".into();
        assert!(cfg.fusion_strategy().is_err());

        cfg.reranker_kind = RerankerKind::Cohere;
        cfg.reranker_endpoint = "https://api.cohere.com/v2/rerank".into();
        cfg.reranker_model = "rerank-v3.5".into();
        cfg.reranker_top_n = "5".into();
        cfg.reranker_api_key = "secret".into();
        assert_eq!(
            cfg.reranker_config().unwrap(),
            RerankerConfig::Http {
                provider: RerankerProvider::Cohere,
                endpoint: "https://api.cohere.com/v2/rerank".into(),
                model: "rerank-v3.5".into(),
                api_key: Some("secret".into()),
                top_n: Some(5),
            }
        );
    }
}
