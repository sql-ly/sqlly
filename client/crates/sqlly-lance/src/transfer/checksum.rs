use arrow::row::{RowConverter, Rows, SortField};
use arrow_array::RecordBatch;
use arrow_schema::Schema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::arrow_error;
use crate::error::Result;
use crate::hashing::encode_hex;

const HASH_STAGING_BYTES: usize = 8 * 1024;

/// Order-sensitive SHA-256 over Arrow's row encoding of every value. Two
/// tables with physically equal column types and the same values in the same
/// order hash equally, whatever file format or batch boundaries they came
/// from. Field names and metadata do not take part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state", content = "value")]
pub enum RowChecksum {
    Sha256(String),
    /// The column types have no row encoding; nothing was hashed.
    Unavailable(String),
}

pub(super) struct RowHasher {
    converter: Option<RowConverter>,
    rows_buffer: Option<Rows>,
    staging: Vec<u8>,
    hasher: Sha256,
    unavailable: Option<String>,
}

impl RowHasher {
    pub(super) fn new(schema: &Schema) -> Self {
        let fields = schema
            .fields()
            .iter()
            .map(|field| SortField::new(field.data_type().clone()))
            .collect::<Vec<_>>();
        if !RowConverter::supports_fields(&fields) {
            return Self::unavailable(
                "one or more column types cannot be hashed in Arrow row format",
            );
        }
        match RowConverter::new(fields) {
            Ok(converter) => {
                let rows_buffer = converter.empty_rows(0, 0);
                Self {
                    converter: Some(converter),
                    rows_buffer: Some(rows_buffer),
                    staging: Vec::with_capacity(HASH_STAGING_BYTES),
                    hasher: Sha256::new(),
                    unavailable: None,
                }
            }
            Err(error) => Self::unavailable(&error.to_string()),
        }
    }

    pub(super) fn unavailable(reason: &str) -> Self {
        Self {
            converter: None,
            rows_buffer: None,
            staging: Vec::new(),
            hasher: Sha256::new(),
            unavailable: Some(reason.to_owned()),
        }
    }

    pub(super) fn update(&mut self, batch: &RecordBatch) -> Result<()> {
        let (Some(converter), Some(rows)) = (&self.converter, &mut self.rows_buffer) else {
            return Ok(());
        };
        if batch.num_rows() == 0 {
            return Ok(());
        }
        rows.clear();
        converter
            .append(rows, batch.columns())
            .map_err(arrow_error("hash rows for validation"))?;
        for row in rows.iter() {
            let bytes: &[u8] = row.as_ref();
            let len_bytes = (bytes.len() as u64).to_le_bytes();
            let needed = len_bytes.len() + bytes.len();
            if needed > HASH_STAGING_BYTES {
                if !self.staging.is_empty() {
                    self.hasher.update(&self.staging);
                    self.staging.clear();
                }
                self.hasher.update(len_bytes);
                self.hasher.update(bytes);
                continue;
            }
            if self.staging.len() + needed > HASH_STAGING_BYTES {
                self.hasher.update(&self.staging);
                self.staging.clear();
            }
            self.staging.extend_from_slice(&len_bytes);
            self.staging.extend_from_slice(bytes);
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> RowChecksum {
        if let Some(reason) = self.unavailable {
            return RowChecksum::Unavailable(reason);
        }
        if !self.staging.is_empty() {
            self.hasher.update(&self.staging);
            self.staging.clear();
        }
        RowChecksum::Sha256(encode_hex(&self.hasher.finalize()))
    }
}
