//! The metrics Azure Monitor documents for `Microsoft.Kusto/clusters`, each
//! with an aggregation the service offers for it.
//! <https://learn.microsoft.com/azure/azure-monitor/reference/supported-metrics/microsoft-kusto-clusters-metrics>

use super::Series;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aggregation {
    Average,
    Maximum,
    Total,
    Count,
}

impl Aggregation {
    pub const ALL: [Self; 4] = [Self::Average, Self::Maximum, Self::Total, Self::Count];

    /// The name in both the request and the reply.
    pub fn id(self) -> &'static str {
        match self {
            Self::Average => "average",
            Self::Maximum => "maximum",
            Self::Total => "total",
            Self::Count => "count",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Percent,
    Count,
    Bytes,
    Seconds,
    Milliseconds,
    Minutes,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetricGroup {
    Cluster,
    Queries,
    Ingestion,
    Streaming,
    Views,
}

impl MetricGroup {
    pub const ALL: [Self; 5] = [
        Self::Cluster,
        Self::Queries,
        Self::Ingestion,
        Self::Streaming,
        Self::Views,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Metric {
    Cpu,
    CacheUtilizationFactor,
    KeepAlive,
    InstanceCount,
    FollowerLatency,
    ThrottledCommands,
    Extents,
    QueryDuration,
    QueryResult,
    ConcurrentQueries,
    ThrottledQueries,
    IngestionLatency,
    IngestionVolume,
    IngestionUtilization,
    IngestionResult,
    BatchDuration,
    BatchSize,
    BatchesProcessed,
    StreamingDataRate,
    StreamingDuration,
    StreamingResults,
    StreamingUtilization,
    ViewAge,
    ViewHealth,
    ViewDataLoss,
    ExportLateness,
    ExportPending,
    PartitioningPercentage,
}

use Metric as M;

/// In the order they are shown.
pub const METRICS: [Metric; 28] = [
    M::Cpu,
    M::CacheUtilizationFactor,
    M::KeepAlive,
    M::InstanceCount,
    M::FollowerLatency,
    M::ThrottledCommands,
    M::Extents,
    M::QueryDuration,
    M::QueryResult,
    M::ConcurrentQueries,
    M::ThrottledQueries,
    M::IngestionLatency,
    M::IngestionVolume,
    M::IngestionUtilization,
    M::IngestionResult,
    M::BatchDuration,
    M::BatchSize,
    M::BatchesProcessed,
    M::StreamingDataRate,
    M::StreamingDuration,
    M::StreamingResults,
    M::StreamingUtilization,
    M::ViewAge,
    M::ViewHealth,
    M::ViewDataLoss,
    M::ExportLateness,
    M::ExportPending,
    M::PartitioningPercentage,
];

/// Something a metric says on Microsoft's own reading of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Concern {
    /// Cache utilization above 100%: the hot data does not fit on disk.
    HotDataDoesNotFit,
    /// Keep alive well under 1: the cluster misses its health checks.
    NotResponding,
    Throttled,
    ViewsUnhealthy,
    ViewDataLoss,
}

impl Metric {
    /// Name in the Azure Monitor API, how to read it, its unit and group.
    fn row(self) -> (&'static str, Aggregation, Unit, MetricGroup) {
        use Aggregation::{Average, Count, Maximum, Total};
        use MetricGroup::{Cluster, Ingestion, Queries, Streaming, Views};
        use Unit as U;
        match self {
            M::Cpu => ("CPU", Average, U::Percent, Cluster),
            M::CacheUtilizationFactor => ("CacheUtilizationFactor", Average, U::Percent, Cluster),
            M::KeepAlive => ("KeepAlive", Average, U::Count, Cluster),
            M::InstanceCount => ("InstanceCount", Average, U::Count, Cluster),
            M::FollowerLatency => ("FollowerLatency", Maximum, U::Milliseconds, Cluster),
            M::ThrottledCommands => ("TotalNumberOfThrottledCommands", Total, U::Count, Cluster),
            M::Extents => ("TotalNumberOfExtents", Average, U::Count, Cluster),
            M::QueryDuration => ("QueryDuration", Average, U::Milliseconds, Queries),
            M::QueryResult => ("QueryResult", Count, U::Count, Queries),
            M::ConcurrentQueries => ("TotalNumberOfConcurrentQueries", Maximum, U::Count, Queries),
            M::ThrottledQueries => ("TotalNumberOfThrottledQueries", Total, U::Count, Queries),
            M::IngestionLatency => ("IngestionLatencyInSeconds", Average, U::Seconds, Ingestion),
            M::IngestionVolume => ("IngestionVolumeInMB", Total, U::Bytes, Ingestion),
            M::IngestionUtilization => ("IngestionUtilization", Average, U::Percent, Ingestion),
            M::IngestionResult => ("IngestionResult", Total, U::Count, Ingestion),
            M::BatchDuration => ("BatchDuration", Average, U::Seconds, Ingestion),
            M::BatchSize => ("BatchSize", Average, U::Bytes, Ingestion),
            M::BatchesProcessed => ("BatchesProcessed", Total, U::Count, Ingestion),
            M::StreamingDataRate => ("StreamingIngestDataRate", Average, U::Bytes, Streaming),
            M::StreamingDuration => (
                "StreamingIngestDuration",
                Average,
                U::Milliseconds,
                Streaming,
            ),
            M::StreamingResults => ("StreamingIngestResults", Count, U::Count, Streaming),
            M::StreamingUtilization => {
                ("StreamingIngestUtilization", Average, U::Percent, Streaming)
            }
            M::ViewAge => ("MaterializedViewAgeSeconds", Maximum, U::Seconds, Views),
            M::ViewHealth => ("MaterializedViewHealth", Average, U::Count, Views),
            M::ViewDataLoss => ("MaterializedViewDataLoss", Maximum, U::Count, Views),
            M::ExportLateness => (
                "ContinuousExportMaxLatenessMinutes",
                Maximum,
                U::Minutes,
                Views,
            ),
            M::ExportPending => ("ContinuousExportPendingCount", Maximum, U::Count, Views),
            M::PartitioningPercentage => ("PartitioningPercentage", Average, U::Percent, Views),
        }
    }

    pub fn id(self) -> &'static str {
        self.row().0
    }

    pub fn aggregation(self) -> Aggregation {
        self.row().1
    }

    pub fn unit(self) -> Unit {
        self.row().2
    }

    pub fn group(self) -> MetricGroup {
        self.row().3
    }

    /// `None` when nothing is wrong *or* nothing was reported; the panel
    /// says which.
    pub fn concern(self, series: &Series) -> Option<Concern> {
        let latest = series.latest()?;
        match self {
            M::CacheUtilizationFactor if latest > 100.0 => Some(Concern::HotDataDoesNotFit),
            M::KeepAlive if latest < 0.9 => Some(Concern::NotResponding),
            M::ThrottledQueries | M::ThrottledCommands if series.maximum()? > 0.0 => {
                Some(Concern::Throttled)
            }
            M::ViewHealth if latest < 1.0 => Some(Concern::ViewsUnhealthy),
            M::ViewDataLoss if series.maximum()? > 0.0 => Some(Concern::ViewDataLoss),
            _ => None,
        }
    }
}

/// How far back the charts go, and the size of one point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Window {
    Hour,
    SixHours,
    Day,
    Week,
}

impl Window {
    pub const ALL: [Self; 4] = [Self::Hour, Self::SixHours, Self::Day, Self::Week];

    pub fn hours(self) -> i64 {
        match self {
            Self::Hour => 1,
            Self::SixHours => 6,
            Self::Day => 24,
            Self::Week => 168,
        }
    }

    /// ISO 8601 length of one point.
    pub fn grain(self) -> &'static str {
        match self {
            Self::Hour => "PT1M",
            Self::SixHours => "PT5M",
            Self::Day => "PT15M",
            Self::Week => "PT1H",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::Point;
    use super::*;

    fn series(values: &[Option<f64>]) -> Series {
        Series {
            id: String::new(),
            points: values
                .iter()
                .enumerate()
                .map(|(i, value)| Point {
                    at: chrono::DateTime::from_timestamp(i as i64 * 60, 0).unwrap(),
                    value: *value,
                })
                .collect(),
            error: None,
        }
    }

    #[test]
    fn every_metric_is_listed_once_and_fits_one_request() {
        let ids: std::collections::BTreeSet<_> = METRICS.iter().map(|m| m.id()).collect();
        assert_eq!(ids.len(), METRICS.len());
        for aggregation in Aggregation::ALL {
            let n = METRICS
                .iter()
                .filter(|m| m.aggregation() == aggregation)
                .count();
            // Azure Monitor takes at most 20 metrics in one request.
            assert!((1..=20).contains(&n), "{aggregation:?}: {n}");
        }
    }

    #[test]
    fn concerns_follow_the_documented_reading() {
        let cache = Metric::CacheUtilizationFactor;
        assert_eq!(cache.concern(&series(&[Some(100.0)])), None);
        assert_eq!(
            cache.concern(&series(&[Some(80.0), Some(130.0), None])),
            Some(Concern::HotDataDoesNotFit)
        );
        assert_eq!(
            Metric::ThrottledQueries.concern(&series(&[Some(3.0), Some(0.0)])),
            Some(Concern::Throttled)
        );
        assert_eq!(
            Metric::KeepAlive.concern(&series(&[Some(0.0)])),
            Some(Concern::NotResponding)
        );
        assert_eq!(Metric::KeepAlive.concern(&series(&[None, None])), None);
    }
}
