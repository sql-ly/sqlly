//! A 2D map of a sample of embeddings, projected on this machine.

use std::sync::Arc;

use sqlly_core::ConnectionProfile;
use tokio_util::sync::CancellationToken;

use super::cell;
use super::vectors::{VectorColumn, vector_values};
use crate::embedding_lab::{PcaProjection2d, project_vectors_2d};
use crate::tool_read::{ErrorMask, ReadError, read_table};

pub const MAX_POINTS: usize = 2_000;
/// Numbers one map may hold: 2,000 points of 1,536 dimensions fit.
const MAX_COMPONENTS: usize = 3_200_000;
/// Fixed, so the same rows always make the same map.
const SEED: u64 = 0x5141_4c4c;

#[derive(Clone, Debug, PartialEq)]
pub struct EmbeddingMap {
    pub projection: PcaProjection2d,
    /// The row key of each point, in the order of the points.
    pub keys: Vec<Vec<String>>,
    /// Rows left out: another length, or a value that did not arrive whole.
    pub skipped: usize,
}

fn points_for(dimensions: Option<u32>) -> usize {
    match dimensions {
        Some(n) => (MAX_COMPONENTS / (n.max(1) as usize)).clamp(2, MAX_POINTS),
        // Unknown until the rows arrive; assume a long one.
        None => MAX_COMPONENTS / 4_000,
    }
}

fn map_sql(column: &VectorColumn, label: Option<&str>) -> String {
    let label = label.map(super::ident);
    let mut more: Vec<(&str, &str)> = label.iter().map(|sql| (sql.as_str(), "label")).collect();
    more.push((column.target.expr.as_str(), "embedding"));
    super::tuning::sample_sql(
        &column.target,
        column.size,
        points_for(column.dimensions),
        &more,
    )
}

/// `Ok(None)`: fewer than two usable rows.
pub async fn embedding_map(
    executor: Arc<dyn crate::QueryExecutor>,
    profile: ConnectionProfile,
    column: VectorColumn,
    label: Option<String>,
    mask: ErrorMask,
    cancel: CancellationToken,
) -> Result<Option<EmbeddingMap>, ReadError> {
    let sql = map_sql(&column, label.as_deref());
    let table = read_table(executor, &profile, &sql, MAX_POINTS, &cancel)
        .await
        .map_err(|error| mask.error(&sql, error))?;
    tokio::task::spawn_blocking(move || {
        let mut expected = column.dimensions.map(|n| n as usize);
        let total = table.rows.len();
        let mut keys = Vec::new();
        let mut points = Vec::new();
        for row in 0..total {
            let (Some(key), Some(text)) = (
                column.target.key.read(&table, row),
                cell(&table, row, "embedding"),
            ) else {
                continue;
            };
            let Ok(values) = vector_values(&text) else {
                continue;
            };
            if *expected.get_or_insert(values.len()) != values.len()
                || (points.len() + 1) * values.len() > MAX_COMPONENTS
            {
                continue;
            }
            points.push((key.join(", "), cell(&table, row, "label"), values));
            keys.push(key);
        }
        let skipped = total - points.len();
        project_vectors_2d(points, SEED).map(|projection| EmbeddingMap {
            projection,
            keys,
            skipped,
        })
    })
    .await
    .map_err(|e| ReadError::Failed(e.to_string()))
}

/// Where a point falls in the unit square, y up, one scale for both axes.
pub fn unit_positions(projection: &PcaProjection2d) -> Vec<(f32, f32)> {
    let range = |values: &mut dyn Iterator<Item = f64>| {
        values.fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), v| {
            (low.min(v), high.max(v))
        })
    };
    let (x0, x1) = range(&mut projection.points.iter().map(|p| p.x));
    let (y0, y1) = range(&mut projection.points.iter().map(|p| p.y));
    let span = (x1 - x0).max(y1 - y0).max(1e-12) * 1.08;
    let place = |v: f64, low: f64, high: f64| (0.5 + (v - (low + high) / 2.0) / span) as f32;
    projection
        .points
        .iter()
        .map(|p| (place(p.x, x0, x1), 1.0 - place(p.y, y0, y1)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::test_support::assert_read;
    use super::super::vectors::tests::column;
    use super::*;

    #[tokio::test]
    async fn an_error_shows_no_masked_key() {
        use crate::tool_read::test_support::{Failing, mask_of, postgres};
        let server = Failing::new(Vec::new(), "invalid value: \"hunter2\"");
        let stop = CancellationToken::new();
        let error = embedding_map(server, postgres(), column(), None, mask_of("id"), stop)
            .await
            .unwrap_err();
        assert!(matches!(error, ReadError::Failed(_)));
        assert!(!error.to_string().contains("hunter2"), "{error}");
    }

    #[test]
    fn the_sample_shrinks_as_vectors_grow() {
        assert_eq!(points_for(Some(3)), MAX_POINTS);
        assert_eq!(points_for(Some(1_536)), MAX_POINTS);
        assert_eq!(points_for(Some(16_000)), 200);
        let sql = map_sql(&column(), Some("body"));
        assert_read(&sql);
        assert!(
            sql.starts_with(
                "SELECT k0::text AS k0, label::text AS label, embedding::text AS embedding FROM (\
                 SELECT \"id\" AS k0, \"body\" AS label, \"embedding\" AS embedding FROM \"app\".\"docs\""
            ),
            "{sql}"
        );
    }

    #[test]
    fn only_the_vectors_that_are_drawn_become_text() {
        let mut large = column();
        large.size.rows = Some(10_000_000);
        for column in [column(), large] {
            let sql = map_sql(&column, None);
            assert_read(&sql);
            let (outer, picked) = sql.split_once("FROM (").unwrap();
            assert!(outer.contains("embedding::text AS embedding"), "{sql}");
            assert!(picked.contains("LIMIT 2000)"), "{sql}");
            assert!(!picked.contains("::text"), "{sql}");
        }
    }

    #[test]
    fn points_stay_inside_the_square_and_keep_their_shape() {
        let points = vec![
            ("a".to_string(), None, vec![0.0, 0.0]),
            ("b".to_string(), None, vec![10.0, 0.0]),
            ("c".to_string(), None, vec![5.0, 1.0]),
        ];
        let projection = project_vectors_2d(points, SEED).unwrap();
        let placed = unit_positions(&projection);
        assert!(
            placed
                .iter()
                .all(|(x, y)| (0.0..=1.0).contains(x) && (0.0..=1.0).contains(y))
        );
        let wide = (placed[0].0 - placed[1].0).abs();
        let tall = (placed[0].1 - placed[2].1).abs();
        assert!(wide > 5.0 * tall, "{wide} by {tall}");
    }
}
