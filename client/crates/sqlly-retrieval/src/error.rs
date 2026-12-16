use thiserror::Error;

use crate::id::RecordId;

#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum VectorError {
    #[error("vectors must not be empty")]
    EmptyVector,
    #[error("vector dimensions differ: left={left}, right={right}")]
    DimensionMismatch { left: usize, right: usize },
    #[error("{vector} vector contains a non-finite value at index {index}")]
    NonFiniteValue { vector: &'static str, index: usize },
    #[error("{vector} vector has zero norm")]
    ZeroNorm { vector: &'static str },
    #[error("vector computation produced a non-finite result")]
    NonFiniteComputation,
}

#[derive(Debug, Error)]
pub enum RetrievalError {
    #[error(transparent)]
    Vector(#[from] VectorError),
    #[error("unsupported {kind} schema version {actual}; expected {expected}")]
    UnsupportedSchema {
        kind: &'static str,
        expected: u32,
        actual: u32,
    },
    #[error("invalid retrieval domain: {0}")]
    InvalidDomain(String),
    /// An invalid project manifest; reads exactly like [`Self::InvalidDomain`].
    #[error("invalid retrieval domain: {}", .0.english())]
    InvalidProject(crate::project::ProjectProblem),
    #[error("duplicate record ID `{0}`")]
    DuplicateRecord(RecordId),
    #[error("top K must be greater than zero")]
    ZeroK,
    #[error("JSON serialization or replay failed: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, RetrievalError>;
