//! DataFusion scalar UDFs for vector similarity and distance calculations:
//! `cosine_distance(a, b)`, `cosine_similarity(a, b)`, `l2_distance(a, b)`,
//! `dot_product(a, b)`, and `hamming_distance(a, b)`.
//!
//! All five accept Arrow `FixedSizeList`, `List`, and `LargeList` vector
//! columns, SQL array literals (`[1.0, 0.0, 0.0]` or `make_array(...)`), and
//! JSON vector strings (`'[0.1, 0.2, 0.3]'`).

use std::sync::Arc;

use arrow_array::cast::AsArray;
use arrow_array::types::{
    Float16Type, Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type,
    UInt16Type, UInt32Type, UInt64Type,
};
use arrow_array::{Array, ArrayRef, Float64Array};
use arrow_schema::DataType;
use datafusion::common::{Result as DfResult, ScalarValue, exec_err};
use datafusion::logical_expr::{
    ColumnarValue, ScalarFunctionArgs, ScalarUDF, ScalarUDFImpl, Signature, Volatility,
};
use datafusion::prelude::SessionContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum VectorMetricUdfKind {
    CosineDistance,
    CosineSimilarity,
    L2Distance,
    DotProduct,
    HammingDistance,
}

impl VectorMetricUdfKind {
    fn name(self) -> &'static str {
        match self {
            Self::CosineDistance => "cosine_distance",
            Self::CosineSimilarity => "cosine_similarity",
            Self::L2Distance => "l2_distance",
            Self::DotProduct => "dot_product",
            Self::HammingDistance => "hamming_distance",
        }
    }
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct VectorMetricUdf {
    kind: VectorMetricUdfKind,
    signature: Signature,
}

impl VectorMetricUdf {
    fn new(kind: VectorMetricUdfKind) -> Self {
        Self {
            kind,
            signature: Signature::any(2, Volatility::Immutable),
        }
    }
}

impl ScalarUDFImpl for VectorMetricUdf {
    fn name(&self) -> &str {
        self.kind.name()
    }

    fn signature(&self) -> &Signature {
        &self.signature
    }

    fn return_type(&self, _arg_types: &[DataType]) -> DfResult<DataType> {
        Ok(DataType::Float64)
    }

    fn invoke_with_args(&self, args: ScalarFunctionArgs) -> DfResult<ColumnarValue> {
        if args.args.len() != 2 {
            return exec_err!(
                "{} expects exactly 2 arguments, got {}",
                self.kind.name(),
                args.args.len()
            );
        }
        let num_rows = args.number_rows;

        if matches!(
            (&args.args[0], &args.args[1]),
            (ColumnarValue::Scalar(_), ColumnarValue::Scalar(_))
        ) {
            let left_arr = args.args[0].to_array(1)?;
            let right_arr = args.args[1].to_array(1)?;
            let out = match self.kind {
                VectorMetricUdfKind::HammingDistance => {
                    compute_hamming_column(&left_arr, &right_arr, 1)?
                }
                _ => compute_float_metric_column(self.kind, &left_arr, &right_arr, 1, None, None)?,
            };
            let scalar = if out.is_null(0) {
                ScalarValue::Float64(None)
            } else {
                ScalarValue::Float64(Some(out.value(0)))
            };
            return Ok(ColumnarValue::Scalar(scalar));
        }

        match self.kind {
            VectorMetricUdfKind::HammingDistance => {
                let left = args.args[0].to_array(num_rows)?;
                let right = args.args[1].to_array(num_rows)?;
                let out = compute_hamming_column(&left, &right, num_rows)?;
                Ok(ColumnarValue::Array(Arc::new(out)))
            }
            _ => {
                // Pre-extract scalar arguments once per batch so JSON strings or
                // array literals are not re-parsed for every row.
                let left_scalar = match &args.args[0] {
                    ColumnarValue::Scalar(s) => Some(extract_f64_from_scalar(s)?),
                    ColumnarValue::Array(_) => None,
                };
                let right_scalar = match &args.args[1] {
                    ColumnarValue::Scalar(s) => Some(extract_f64_from_scalar(s)?),
                    ColumnarValue::Array(_) => None,
                };
                let left = match &args.args[0] {
                    ColumnarValue::Array(a) => a.clone(),
                    ColumnarValue::Scalar(_) => args.args[0].to_array(1)?,
                };
                let right = match &args.args[1] {
                    ColumnarValue::Array(a) => a.clone(),
                    ColumnarValue::Scalar(_) => args.args[1].to_array(1)?,
                };
                let out = compute_float_metric_column(
                    self.kind,
                    &left,
                    &right,
                    num_rows,
                    left_scalar.as_ref(),
                    right_scalar.as_ref(),
                )?;
                Ok(ColumnarValue::Array(Arc::new(out)))
            }
        }
    }
}

pub(crate) fn register_vector_udfs(ctx: &SessionContext) {
    for kind in [
        VectorMetricUdfKind::CosineDistance,
        VectorMetricUdfKind::CosineSimilarity,
        VectorMetricUdfKind::L2Distance,
        VectorMetricUdfKind::DotProduct,
        VectorMetricUdfKind::HammingDistance,
    ] {
        ctx.register_udf(ScalarUDF::from(VectorMetricUdf::new(kind)));
    }
}

fn parse_json_f64_vector(raw: &str) -> DfResult<Vec<f64>> {
    let parsed: Vec<f64> = serde_json::from_str(raw.trim()).map_err(|e| {
        datafusion::error::DataFusionError::Execution(format!(
            "invalid JSON vector literal `{raw}`: {e}"
        ))
    })?;
    if !parsed.iter().all(|v| v.is_finite()) {
        return exec_err!("JSON vector literal contains non-finite value");
    }
    Ok(parsed)
}

fn parse_json_u8_vector(raw: &str) -> DfResult<Vec<u8>> {
    serde_json::from_str(raw.trim()).map_err(|e| {
        datafusion::error::DataFusionError::Execution(format!(
            "invalid JSON byte vector literal `{raw}`: {e}"
        ))
    })
}

fn extract_f64_from_scalar(scalar: &ScalarValue) -> DfResult<Option<Vec<f64>>> {
    if scalar.is_null() {
        return Ok(None);
    }
    match scalar {
        ScalarValue::Utf8(Some(s))
        | ScalarValue::LargeUtf8(Some(s))
        | ScalarValue::Utf8View(Some(s)) => Ok(Some(parse_json_f64_vector(s)?)),
        _ => {
            let arr = scalar.to_array_of_size(1)?;
            extract_f64_row(&arr, 0)
        }
    }
}

fn extract_f64_row(array: &ArrayRef, row: usize) -> DfResult<Option<Vec<f64>>> {
    if array.is_null(row) {
        return Ok(None);
    }
    match array.data_type() {
        DataType::Null => Ok(None),
        DataType::Utf8 => {
            let s = array.as_string::<i32>().value(row);
            Ok(Some(parse_json_f64_vector(s)?))
        }
        DataType::LargeUtf8 => {
            let s = array.as_string::<i64>().value(row);
            Ok(Some(parse_json_f64_vector(s)?))
        }
        DataType::Utf8View => {
            let s = array.as_string_view().value(row);
            Ok(Some(parse_json_f64_vector(s)?))
        }
        _ => match extract_list_row(array, row)? {
            Some(list_arr) => extract_f64_values(&list_arr),
            None => Ok(None),
        },
    }
}

fn extract_u8_row(array: &ArrayRef, row: usize) -> DfResult<Option<Vec<u8>>> {
    if array.is_null(row) {
        return Ok(None);
    }
    match array.data_type() {
        DataType::Null => Ok(None),
        DataType::Utf8 => {
            let s = array.as_string::<i32>().value(row);
            Ok(Some(parse_json_u8_vector(s)?))
        }
        DataType::LargeUtf8 => {
            let s = array.as_string::<i64>().value(row);
            Ok(Some(parse_json_u8_vector(s)?))
        }
        DataType::Utf8View => {
            let s = array.as_string_view().value(row);
            Ok(Some(parse_json_u8_vector(s)?))
        }
        _ => match extract_list_row(array, row)? {
            Some(list_arr) => extract_u8_values(&list_arr),
            None => Ok(None),
        },
    }
}

fn extract_list_row(array: &ArrayRef, row: usize) -> DfResult<Option<ArrayRef>> {
    if array.is_null(row) {
        return Ok(None);
    }
    match array.data_type() {
        DataType::FixedSizeList(_, _) => {
            let list = array.as_fixed_size_list();
            if list.is_null(row) {
                Ok(None)
            } else {
                Ok(Some(list.value(row)))
            }
        }
        DataType::List(_) => {
            let list = array.as_list::<i32>();
            if list.is_null(row) {
                Ok(None)
            } else {
                Ok(Some(list.value(row)))
            }
        }
        DataType::LargeList(_) => {
            let list = array.as_list::<i64>();
            if list.is_null(row) {
                Ok(None)
            } else {
                Ok(Some(list.value(row)))
            }
        }
        other => exec_err!(
            "vector UDF expects FixedSizeList, List, LargeList, or JSON string argument, got {other}"
        ),
    }
}

fn extract_f64_values(values: &ArrayRef) -> DfResult<Option<Vec<f64>>> {
    if values.null_count() > 0 {
        return Ok(None);
    }
    let out = match values.data_type() {
        DataType::Float32 => values
            .as_primitive::<Float32Type>()
            .values()
            .iter()
            .map(|&v| f64::from(v))
            .collect(),
        DataType::Float64 => values.as_primitive::<Float64Type>().values().to_vec(),
        DataType::Float16 => values
            .as_primitive::<Float16Type>()
            .values()
            .iter()
            .map(|&v| f64::from(v.to_f32()))
            .collect(),
        DataType::Int8 => values
            .as_primitive::<Int8Type>()
            .values()
            .iter()
            .map(|&v| f64::from(v))
            .collect(),
        DataType::Int16 => values
            .as_primitive::<Int16Type>()
            .values()
            .iter()
            .map(|&v| f64::from(v))
            .collect(),
        DataType::Int32 => values
            .as_primitive::<Int32Type>()
            .values()
            .iter()
            .map(|&v| f64::from(v))
            .collect(),
        DataType::Int64 => values
            .as_primitive::<Int64Type>()
            .values()
            .iter()
            .map(|&v| v as f64)
            .collect(),
        DataType::UInt8 => values
            .as_primitive::<UInt8Type>()
            .values()
            .iter()
            .map(|&v| f64::from(v))
            .collect(),
        DataType::UInt16 => values
            .as_primitive::<UInt16Type>()
            .values()
            .iter()
            .map(|&v| f64::from(v))
            .collect(),
        DataType::UInt32 => values
            .as_primitive::<UInt32Type>()
            .values()
            .iter()
            .map(|&v| f64::from(v))
            .collect(),
        DataType::UInt64 => values
            .as_primitive::<UInt64Type>()
            .values()
            .iter()
            .map(|&v| v as f64)
            .collect(),
        other => {
            return exec_err!("unsupported vector element type `{other}` for float distance UDF");
        }
    };
    Ok(Some(out))
}

fn extract_u8_values(values: &ArrayRef) -> DfResult<Option<Vec<u8>>> {
    if values.null_count() > 0 {
        return Ok(None);
    }
    let out = match values.data_type() {
        DataType::UInt8 => values.as_primitive::<UInt8Type>().values().to_vec(),
        DataType::Int64 => {
            let mut bytes = Vec::with_capacity(values.len());
            for &v in values.as_primitive::<Int64Type>().values() {
                let b = u8::try_from(v).map_err(|_| {
                    datafusion::error::DataFusionError::Execution(format!(
                        "hamming_distance element {v} is out of UInt8 range 0..=255"
                    ))
                })?;
                bytes.push(b);
            }
            bytes
        }
        DataType::Int32 => {
            let mut bytes = Vec::with_capacity(values.len());
            for &v in values.as_primitive::<Int32Type>().values() {
                let b = u8::try_from(v).map_err(|_| {
                    datafusion::error::DataFusionError::Execution(format!(
                        "hamming_distance element {v} is out of UInt8 range 0..=255"
                    ))
                })?;
                bytes.push(b);
            }
            bytes
        }
        DataType::UInt64 => {
            let mut bytes = Vec::with_capacity(values.len());
            for &v in values.as_primitive::<UInt64Type>().values() {
                let b = u8::try_from(v).map_err(|_| {
                    datafusion::error::DataFusionError::Execution(format!(
                        "hamming_distance element {v} is out of UInt8 range 0..=255"
                    ))
                })?;
                bytes.push(b);
            }
            bytes
        }
        DataType::UInt32 => {
            let mut bytes = Vec::with_capacity(values.len());
            for &v in values.as_primitive::<UInt32Type>().values() {
                let b = u8::try_from(v).map_err(|_| {
                    datafusion::error::DataFusionError::Execution(format!(
                        "hamming_distance element {v} is out of UInt8 range 0..=255"
                    ))
                })?;
                bytes.push(b);
            }
            bytes
        }
        other => {
            return exec_err!(
                "unsupported vector element type `{other}` for hamming_distance (expected UInt8 or integer 0..=255)"
            );
        }
    };
    Ok(Some(out))
}

fn eval_float_metric(kind: VectorMetricUdfKind, a: &[f64], b: &[f64]) -> DfResult<f64> {
    if a.len() != b.len() {
        return exec_err!(
            "{} vector dimension mismatch: {} vs {}",
            kind.name(),
            a.len(),
            b.len()
        );
    }
    let val = match kind {
        VectorMetricUdfKind::CosineDistance | VectorMetricUdfKind::CosineSimilarity => {
            let mut dot = 0.0_f64;
            let mut norm_a = 0.0_f64;
            let mut norm_b = 0.0_f64;
            for (&x, &y) in a.iter().zip(b.iter()) {
                dot += x * y;
                norm_a += x * x;
                norm_b += y * y;
            }
            let denom = norm_a.sqrt() * norm_b.sqrt();
            let sim = if denom == 0.0 {
                0.0
            } else {
                (dot / denom).clamp(-1.0, 1.0)
            };
            if kind == VectorMetricUdfKind::CosineSimilarity {
                sim
            } else {
                1.0 - sim
            }
        }
        VectorMetricUdfKind::L2Distance => {
            let sum_sq: f64 = a
                .iter()
                .zip(b.iter())
                .map(|(&x, &y)| {
                    let d = x - y;
                    d * d
                })
                .sum();
            sum_sq.sqrt()
        }
        VectorMetricUdfKind::DotProduct => a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum(),
        VectorMetricUdfKind::HammingDistance => unreachable!(),
    };
    Ok(val)
}

fn compute_float_metric_column(
    kind: VectorMetricUdfKind,
    left: &ArrayRef,
    right: &ArrayRef,
    num_rows: usize,
    left_scalar: Option<&Option<Vec<f64>>>,
    right_scalar: Option<&Option<Vec<f64>>>,
) -> DfResult<Float64Array> {
    let mut results = Vec::with_capacity(num_rows);
    for row in 0..num_rows {
        let a_owned;
        let a: &[f64] = match left_scalar {
            Some(Some(v)) => v.as_slice(),
            Some(None) => {
                results.push(None);
                continue;
            }
            None => match extract_f64_row(left, row)? {
                Some(v) => {
                    a_owned = v;
                    a_owned.as_slice()
                }
                None => {
                    results.push(None);
                    continue;
                }
            },
        };
        let b_owned;
        let b: &[f64] = match right_scalar {
            Some(Some(v)) => v.as_slice(),
            Some(None) => {
                results.push(None);
                continue;
            }
            None => match extract_f64_row(right, row)? {
                Some(v) => {
                    b_owned = v;
                    b_owned.as_slice()
                }
                None => {
                    results.push(None);
                    continue;
                }
            },
        };
        results.push(Some(eval_float_metric(kind, a, b)?));
    }
    Ok(Float64Array::from(results))
}

fn compute_hamming_column(
    left: &ArrayRef,
    right: &ArrayRef,
    num_rows: usize,
) -> DfResult<Float64Array> {
    let mut results = Vec::with_capacity(num_rows);
    for row in 0..num_rows {
        let (Some(a), Some(b)) = (extract_u8_row(left, row)?, extract_u8_row(right, row)?) else {
            results.push(None);
            continue;
        };
        if a.len() != b.len() {
            return exec_err!(
                "hamming_distance vector dimension mismatch: {} vs {}",
                a.len(),
                b.len()
            );
        }
        let bits: u64 = a
            .iter()
            .zip(b.iter())
            .map(|(&x, &y)| u64::from((x ^ y).count_ones()))
            .sum();
        results.push(Some(bits as f64));
    }
    Ok(Float64Array::from(results))
}
