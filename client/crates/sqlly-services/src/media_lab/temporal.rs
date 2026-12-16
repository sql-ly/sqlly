//! Audio/video facts that SQLLY reports without decoding media: the container
//! kind from magic bytes, and segment/timecode values only from real dataset
//! columns. Anything the dataset does not record is `Unavailable`.

use arrow_array::cast::AsArray;
use arrow_array::types::{Float32Type, Float64Type, Int32Type, Int64Type, UInt32Type, UInt64Type};
use arrow_array::{Array, RecordBatch};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use sqlly_lance::{CancellationToken, DataType, LanceAdapter, LanceError, ScanRequest};

use super::{MAX_GALLERY_LIMIT, MediaLabError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AvContainer {
    Wav,
    Mp3,
    Flac,
    Ogg,
    Mp4,
    WebM,
}

impl AvContainer {
    pub fn mime(self) -> &'static str {
        match self {
            Self::Wav => "audio/wav",
            Self::Mp3 => "audio/mpeg",
            Self::Flac => "audio/flac",
            Self::Ogg => "audio/ogg",
            Self::Mp4 => "video/mp4",
            Self::WebM => "video/webm",
        }
    }
}

/// Magic-byte detection only; nothing is parsed beyond the signature.
pub fn sniff_av_container(bytes: &[u8]) -> Option<AvContainer> {
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        Some(AvContainer::Wav)
    } else if bytes.starts_with(b"ID3")
        || (bytes.len() >= 2 && bytes[0] == 0xFF && bytes[1] & 0xE0 == 0xE0)
    {
        Some(AvContainer::Mp3)
    } else if bytes.starts_with(b"fLaC") {
        Some(AvContainer::Flac)
    } else if bytes.starts_with(b"OggS") {
        Some(AvContainer::Ogg)
    } else if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        Some(AvContainer::Mp4)
    } else if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        Some(AvContainer::WebM)
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum TemporalValue {
    /// Read from the named dataset column, in seconds.
    FromColumn {
        column: String,
        seconds: f64,
    },
    /// Computed locally from two real columns (end − start).
    Derived {
        seconds: f64,
        from: [String; 2],
    },
    Unavailable {
        reason: String,
    },
}

impl TemporalValue {
    pub fn seconds(&self) -> Option<f64> {
        match self {
            Self::FromColumn { seconds, .. } | Self::Derived { seconds, .. } => Some(*seconds),
            Self::Unavailable { .. } => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TemporalMediaRequest {
    pub table: String,
    pub version: Option<u64>,
    pub id_column: String,
    /// Numeric columns holding seconds. Unset columns report `Unavailable`.
    pub segment_start_column: Option<String>,
    pub segment_end_column: Option<String>,
    pub duration_column: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TemporalMediaItem {
    pub id: String,
    pub segment_start: TemporalValue,
    pub segment_end: TemporalValue,
    pub duration: TemporalValue,
}

pub async fn temporal_media_metadata(
    adapter: &LanceAdapter,
    request: &TemporalMediaRequest,
    cancellation: &CancellationToken,
) -> Result<Vec<TemporalMediaItem>, MediaLabError> {
    if request.limit == 0 || request.limit > MAX_GALLERY_LIMIT {
        return Err(MediaLabError::InvalidInput(format!(
            "limit must be in 1..={MAX_GALLERY_LIMIT}"
        )));
    }
    let schema = adapter
        .schema(&request.table, request.version, cancellation)
        .await?;
    let mut projection = vec![request.id_column.clone()];
    for column in [
        &request.segment_start_column,
        &request.segment_end_column,
        &request.duration_column,
    ]
    .into_iter()
    .flatten()
    {
        let field = schema.arrow_schema.field_with_name(column).map_err(|_| {
            MediaLabError::Lance(LanceError::UnknownColumn {
                table: request.table.clone(),
                column: column.clone(),
            })
        })?;
        if !field.data_type().is_numeric() {
            return Err(MediaLabError::InvalidInput(format!(
                "time column `{column}` is {}, not a numeric seconds column",
                field.data_type()
            )));
        }
        if !projection.contains(column) {
            projection.push(column.clone());
        }
    }
    let mut scan = ScanRequest::new(&request.table);
    scan.version = Some(schema.resolved_version);
    scan.projection = projection;
    scan.limit = request.limit;
    scan.offset = request.offset;
    let mut stream = adapter.scan(scan, cancellation.clone()).await?.stream;
    let mut items = Vec::new();
    while let Some(batch) = stream.try_next().await? {
        if cancellation.is_cancelled() {
            return Err(LanceError::Cancelled.into());
        }
        let id_reader = crate::lance_util::ScalarIdReader::from_batch(&batch, &request.id_column);
        for row in 0..batch.num_rows() {
            let id = id_reader.get_string(row).ok_or_else(|| {
                MediaLabError::InvalidInput(format!(
                    "ID column `{}` is null or unsupported at row {row}",
                    request.id_column
                ))
            })?;
            let start = column_value(&batch, request.segment_start_column.as_deref(), row);
            let end = column_value(&batch, request.segment_end_column.as_deref(), row);
            let mut duration = column_value(&batch, request.duration_column.as_deref(), row);
            if duration.seconds().is_none()
                && let (
                    TemporalValue::FromColumn {
                        column: a,
                        seconds: s,
                    },
                    TemporalValue::FromColumn {
                        column: b,
                        seconds: e,
                    },
                ) = (&start, &end)
                && e >= s
            {
                duration = TemporalValue::Derived {
                    seconds: e - s,
                    from: [a.clone(), b.clone()],
                };
            }
            items.push(TemporalMediaItem {
                id,
                segment_start: start,
                segment_end: end,
                duration,
            });
        }
    }
    Ok(items)
}

fn column_value(batch: &RecordBatch, column: Option<&str>, row: usize) -> TemporalValue {
    let Some(column) = column else {
        return TemporalValue::Unavailable {
            reason: "the dataset has no column for this value".to_owned(),
        };
    };
    let Some(array) = batch.column_by_name(column) else {
        return TemporalValue::Unavailable {
            reason: format!("column `{column}` is missing from the scan"),
        };
    };
    if array.is_null(row) {
        return TemporalValue::Unavailable {
            reason: format!("`{column}` is null for this row"),
        };
    }
    let seconds = match array.data_type() {
        DataType::Float64 => array.as_primitive::<Float64Type>().value(row),
        DataType::Float32 => f64::from(array.as_primitive::<Float32Type>().value(row)),
        DataType::Int64 => array.as_primitive::<Int64Type>().value(row) as f64,
        DataType::Int32 => f64::from(array.as_primitive::<Int32Type>().value(row)),
        DataType::UInt64 => array.as_primitive::<UInt64Type>().value(row) as f64,
        DataType::UInt32 => f64::from(array.as_primitive::<UInt32Type>().value(row)),
        other => {
            return TemporalValue::Unavailable {
                reason: format!("`{column}` has unsupported type {other}"),
            };
        }
    };
    if !seconds.is_finite() || seconds < 0.0 {
        return TemporalValue::Unavailable {
            reason: format!("`{column}` holds {seconds}, not a valid time in seconds"),
        };
    }
    TemporalValue::FromColumn {
        column: column.to_owned(),
        seconds,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_common_containers_and_rejects_images() {
        assert_eq!(
            sniff_av_container(b"RIFF\0\0\0\0WAVEfmt "),
            Some(AvContainer::Wav)
        );
        assert_eq!(sniff_av_container(b"ID3\x04"), Some(AvContainer::Mp3));
        assert_eq!(
            sniff_av_container(b"\0\0\0\x18ftypmp42"),
            Some(AvContainer::Mp4)
        );
        assert_eq!(sniff_av_container(b"OggS\0"), Some(AvContainer::Ogg));
        assert_eq!(sniff_av_container(b"\x89PNG\r\n\x1a\n"), None);
    }
}
