//! Pure state and derived rows for the Embedding Observatory: the profile
//! form, anomaly rows and the lasso/selection geometry for the PCA scatter.
//! Validation rules and repair drafts live in `rules_model`. Nothing here
//! touches GPUI.

use sqlly_services::embedding_lab::{
    AnomalyBucket, EmbeddingProfileReport, EmbeddingProfileRequest, MAX_PROFILE_ROW_BUDGET,
    MAX_SAMPLE_BUDGET, NormDistribution, PcaPoint2d, VersionOverlayReport, VersionPointStatus,
};

use crate::lance::lab_backend::LabSchema;

/// Label the embedding lab files nulls under.
pub const NULL_LABEL: &str = "<null>";

#[derive(Debug, Clone, PartialEq)]
pub struct ObservatoryForm {
    pub vector_column: Option<String>,
    pub id_column: Option<String>,
    /// `None` colours every point the same and skips label balance.
    pub label_column: Option<String>,
    pub compare_version: Option<u64>,
    pub row_budget: String,
    pub sample_budget: String,
    /// Required for a variable-length column; optional for a fixed-size one,
    /// where a value different from the schema flags every row.
    pub expected_dimensions: String,
}

impl Default for ObservatoryForm {
    fn default() -> Self {
        Self {
            vector_column: None,
            id_column: None,
            label_column: None,
            compare_version: None,
            row_budget: "25000".into(),
            sample_budget: "512".into(),
            expected_dimensions: String::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObservatoryValidation {
    VectorColumnRequired,
    IdColumnRequired,
    SameColumn,
    LabelColumnReserved,
    RowBudget,
    SampleBudget,
    SameVersion,
    ExpectedDimensions,
}

/// Largest expected dimension the form accepts.
pub const MAX_EXPECTED_DIMENSIONS: usize = 65_536;

impl ObservatoryForm {
    pub fn set_schema(&mut self, schema: &LabSchema, preferred_id: Option<&str>) {
        let choices = super::drift_model::vector_choices(schema);
        if self
            .vector_column
            .as_ref()
            .is_none_or(|selected| !choices.iter().any(|choice| &choice.path == selected))
        {
            self.vector_column = choices.first().map(|choice| choice.path.clone());
        }
        let keep_id = self
            .id_column
            .as_ref()
            .is_some_and(|selected| schema.id_columns.contains(selected));
        if !keep_id {
            let id = preferred_id
                .filter(|id| schema.id_columns.contains(&id.to_string()))
                .or_else(|| schema.id_columns.first().map(String::as_str));
            self.id_column = id.map(ToOwned::to_owned);
        }
        if self
            .label_column
            .as_ref()
            .is_some_and(|selected| selected == &self.id_column.clone().unwrap_or_default())
        {
            self.label_column = None;
        }
    }

    /// Candidates for the label column: every scalar column except the id.
    pub fn label_candidates<'a>(&self, schema: &'a LabSchema) -> Vec<&'a str> {
        schema
            .scalar_columns
            .iter()
            .map(String::as_str)
            .filter(|column| Some(*column) != self.id_column.as_deref())
            .collect()
    }

    pub fn request(
        &self,
        table: &str,
        version: Option<u64>,
        schema: &LabSchema,
    ) -> Result<EmbeddingProfileRequest, ObservatoryValidation> {
        let Some(vector_column) = self.vector_column.clone() else {
            return Err(ObservatoryValidation::VectorColumnRequired);
        };
        let Some(id_column) = self.id_column.clone() else {
            return Err(ObservatoryValidation::IdColumnRequired);
        };
        if vector_column == id_column {
            return Err(ObservatoryValidation::SameColumn);
        }
        if self.label_column.as_ref() == Some(&id_column) {
            return Err(ObservatoryValidation::LabelColumnReserved);
        }
        let row_budget = crate::lance::view_support::parse_bounded_usize(
            &self.row_budget,
            1,
            MAX_PROFILE_ROW_BUDGET,
        )
        .ok_or(ObservatoryValidation::RowBudget)?;
        let sample_budget = crate::lance::view_support::parse_bounded_usize(
            &self.sample_budget,
            1,
            MAX_SAMPLE_BUDGET,
        )
        .ok_or(ObservatoryValidation::SampleBudget)?;
        let fixed = schema
            .vector_columns
            .iter()
            .any(|column| column.path == vector_column);
        let expected_dimensions = match self.expected_dimensions.trim() {
            "" if fixed => None,
            raw => Some(
                crate::lance::view_support::parse_bounded_usize(raw, 1, MAX_EXPECTED_DIMENSIONS)
                    .ok_or(ObservatoryValidation::ExpectedDimensions)?,
            ),
        };
        let resolved = version.unwrap_or(schema.resolved_version);
        if self.compare_version == Some(resolved) {
            return Err(ObservatoryValidation::SameVersion);
        }
        let mut request = EmbeddingProfileRequest::new(table, vector_column, id_column);
        request.version = version;
        request.compare_version = self.compare_version;
        request.label_column = self.label_column.clone();
        request.row_budget = row_budget;
        request.sample_budget = sample_budget;
        request.expected_dimensions = expected_dimensions;
        Ok(request)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum AnomalyKind {
    MissingVectors,
    DimensionMismatches,
    NonFiniteVectors,
    ZeroVectors,
    NearZeroVectors,
    ConstantVectors,
    NormOutliers,
}

impl AnomalyKind {
    pub const ALL: [Self; 7] = [
        Self::MissingVectors,
        Self::DimensionMismatches,
        Self::NonFiniteVectors,
        Self::ZeroVectors,
        Self::NearZeroVectors,
        Self::ConstantVectors,
        Self::NormOutliers,
    ];

    /// Localization key for the bucket's name.
    pub fn key(self) -> &'static str {
        match self {
            Self::MissingVectors => "lance.observatory.anomaly_missing",
            Self::DimensionMismatches => "lance.observatory.anomaly_dimension",
            Self::NonFiniteVectors => "lance.observatory.anomaly_non_finite",
            Self::ZeroVectors => "lance.observatory.anomaly_zero",
            Self::NearZeroVectors => "lance.observatory.anomaly_near_zero",
            Self::ConstantVectors => "lance.observatory.anomaly_constant",
            Self::NormOutliers => "lance.observatory.anomaly_outlier",
        }
    }

    /// What the anomaly means, from the catalog. The scan's own `note` is
    /// the English fallback; each kind has exactly one fixed note, so the
    /// GUI maps by kind on screen and in exported reports
    /// ([`localized_report`]).
    pub fn note_key(self) -> &'static str {
        match self {
            Self::MissingVectors => "lance.observatory.anomaly_note_missing",
            Self::DimensionMismatches => "lance.observatory.anomaly_note_dimension",
            Self::NonFiniteVectors => "lance.observatory.anomaly_note_non_finite",
            Self::ZeroVectors => "lance.observatory.anomaly_note_zero",
            Self::NearZeroVectors => "lance.observatory.anomaly_note_near_zero",
            Self::ConstantVectors => "lance.observatory.anomaly_note_constant",
            Self::NormOutliers => "lance.observatory.anomaly_note_outlier",
        }
    }

    /// The stable, untranslated id the scan writes into the bucket's
    /// `kind` (and an exported report keeps).
    pub fn id(self) -> &'static str {
        match self {
            Self::MissingVectors => "missing_vectors",
            Self::DimensionMismatches => "dimension_mismatches",
            Self::NonFiniteVectors => "non_finite_vectors",
            Self::ZeroVectors => "zero_vectors",
            Self::NearZeroVectors => "near_zero_vectors",
            Self::ConstantVectors => "constant_vectors",
            Self::NormOutliers => "norm_outliers",
        }
    }

    fn bucket_mut(self, report: &mut EmbeddingProfileReport) -> &mut AnomalyBucket {
        match self {
            Self::MissingVectors => &mut report.missing_vectors,
            Self::DimensionMismatches => &mut report.dimension_mismatches,
            Self::NonFiniteVectors => &mut report.non_finite_vectors,
            Self::ZeroVectors => &mut report.zero_vectors,
            Self::NearZeroVectors => &mut report.near_zero_vectors,
            Self::ConstantVectors => &mut report.constant_vectors,
            Self::NormOutliers => &mut report.suspicious_norm_outliers,
        }
    }

    pub fn bucket(self, report: &EmbeddingProfileReport) -> &AnomalyBucket {
        match self {
            Self::MissingVectors => &report.missing_vectors,
            Self::DimensionMismatches => &report.dimension_mismatches,
            Self::NonFiniteVectors => &report.non_finite_vectors,
            Self::ZeroVectors => &report.zero_vectors,
            Self::NearZeroVectors => &report.near_zero_vectors,
            Self::ConstantVectors => &report.constant_vectors,
            Self::NormOutliers => &report.suspicious_norm_outliers,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnomalyRow {
    pub kind: AnomalyKind,
    pub count: usize,
    /// True only when the lab proved the vector is invalid; a flagged row is
    /// otherwise a suspected issue for the user to review.
    pub verified_invalid: bool,
    pub example_ids: Vec<String>,
    pub note: String,
}

/// A copy of `report` for export: every anomaly bucket keeps its stable
/// `kind` id and carries `note(kind)` (the catalog text in the user's
/// language) instead of the scan's English note.
pub fn localized_report(
    report: &EmbeddingProfileReport,
    note: impl Fn(AnomalyKind) -> String,
) -> EmbeddingProfileReport {
    let mut report = report.clone();
    for kind in AnomalyKind::ALL {
        let bucket = kind.bucket_mut(&mut report);
        bucket.kind = kind.id().to_owned();
        bucket.note = note(kind);
    }
    report
}

pub fn anomaly_rows(report: &EmbeddingProfileReport) -> Vec<AnomalyRow> {
    AnomalyKind::ALL
        .into_iter()
        .map(|kind| {
            let bucket = kind.bucket(report);
            AnomalyRow {
                kind,
                count: bucket.count,
                verified_invalid: bucket.is_verified_invalid,
                example_ids: bucket.example_ids.clone(),
                note: bucket.note.clone(),
            }
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct LabelRow {
    pub label: String,
    pub count: usize,
    pub share: f64,
}

pub fn label_rows(counts: &std::collections::BTreeMap<String, usize>) -> Vec<LabelRow> {
    let total: usize = counts.values().sum();
    counts
        .iter()
        .map(|(label, count)| LabelRow {
            label: label.clone(),
            share: if total == 0 {
                0.0
            } else {
                *count as f64 / total as f64
            },
            count: *count,
        })
        .collect()
}

/// Norm statistics in a fixed order: valid count, min, p10, p50, p90, p95,
/// max, mean, standard deviation.
pub fn norm_stats(distribution: &NormDistribution) -> Vec<Option<f64>> {
    vec![
        Some(distribution.valid_count as f64),
        distribution.min,
        distribution.p10,
        distribution.p50,
        distribution.p90,
        distribution.p95,
        distribution.max,
        distribution.mean,
        distribution.std_dev,
    ]
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlanePoint {
    pub x: f64,
    pub y: f64,
}

/// A point on the plot in normalized coordinates: (0, 0) is the top-left
/// corner of the plot area and (1, 1) the bottom-right.
impl PlanePoint {
    pub const fn new(x: f64, y: f64) -> Self {
        Self { x, y }
    }
}

/// Maps PCA coordinates onto the unit square with a small margin, keeping the
/// aspect ratio so clusters are not stretched.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScatterScale {
    min_x: f64,
    min_y: f64,
    span: f64,
}

impl Default for ScatterScale {
    fn default() -> Self {
        Self::fit(&[])
    }
}

impl ScatterScale {
    pub const MARGIN: f64 = 0.06;

    pub fn fit(points: &[PcaPoint2d]) -> Self {
        Self::fit_with_overlay(points, None)
    }

    /// Fits the unit square over both the base PCA points and any compare-version
    /// overlay coordinates so moved and added Version B points stay inside the plot.
    pub fn fit_with_overlay(points: &[PcaPoint2d], overlay: Option<&VersionOverlayReport>) -> Self {
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut include = |x: f64, y: f64| {
            if x.is_finite() && y.is_finite() {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        };
        for point in points {
            include(point.x, point.y);
        }
        if let Some(overlay) = overlay {
            for point in &overlay.points {
                include(f64::from(point.x_a), f64::from(point.y_a));
                if let (Some(xb), Some(yb)) = (point.x_b, point.y_b) {
                    include(f64::from(xb), f64::from(yb));
                }
            }
        }
        if !min_x.is_finite() {
            return Self {
                min_x: -1.0,
                min_y: -1.0,
                span: 2.0,
            };
        }
        let mut span = (max_x - min_x).max(max_y - min_y);
        if span <= f64::EPSILON {
            span = 1.0;
        }
        // Pad so the data fills the plane between MARGIN and 1 - MARGIN on
        // its wider axis, and centre both axes: a narrow (or flat) PC2 sits
        // across the middle of the plot instead of along its top edge.
        let pad = span * Self::MARGIN / (1.0 - 2.0 * Self::MARGIN);
        let total = span + 2.0 * pad;
        Self {
            min_x: (min_x + max_x) / 2.0 - total / 2.0,
            min_y: (min_y + max_y) / 2.0 - total / 2.0,
            span: total,
        }
    }

    /// Returns `None` for non-finite coordinates so they are never painted.
    pub fn place(&self, x: f64, y: f64) -> Option<PlanePoint> {
        if !x.is_finite() || !y.is_finite() || self.span <= 0.0 {
            return None;
        }
        Some(PlanePoint::new(
            ((x - self.min_x) / self.span).clamp(0.0, 1.0),
            ((y - self.min_y) / self.span).clamp(0.0, 1.0),
        ))
    }
}

/// How many dimensions the sampled points actually spread over. PCA puts
/// the larger variance on PC1, so a one-dimensional sample is always flat
/// along PC2.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScatterSpread {
    /// Spread on both axes, or no finite points at all.
    Plane,
    /// Every point has (almost) the same PC2: they lie on one line.
    Line,
    /// Every point projects to the same place.
    Point,
}

impl ScatterSpread {
    /// A PC2 range this small against the PC1 range draws as a flat line.
    const FLAT_RATIO: f64 = 1e-6;

    pub fn of(points: &[PcaPoint2d]) -> Self {
        let mut finite = points
            .iter()
            .filter(|point| point.x.is_finite() && point.y.is_finite())
            .peekable();
        if finite.peek().is_none() {
            return Self::Plane;
        }
        let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
        let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
        for point in finite {
            min_x = min_x.min(point.x);
            max_x = max_x.max(point.x);
            min_y = min_y.min(point.y);
            max_y = max_y.max(point.y);
        }
        let (span_x, span_y) = (max_x - min_x, max_y - min_y);
        let widest = span_x.max(span_y);
        if widest <= f64::EPSILON {
            Self::Point
        } else if span_y <= widest * Self::FLAT_RATIO {
            Self::Line
        } else {
            Self::Plane
        }
    }
}

/// Ray-casting point-in-polygon test. Fewer than three vertices selects
/// nothing, so a stray click never clears the selection.
pub fn point_in_polygon(point: PlanePoint, polygon: &[PlanePoint]) -> bool {
    let mut previous = match polygon.last() {
        Some(last) if polygon.len() >= 3 => *last,
        _ => return false,
    };
    let mut inside = false;
    for current in polygon {
        let straddles = (current.y > point.y) != (previous.y > point.y);
        if straddles {
            let crossing_x = (previous.x - current.x) * (point.y - current.y)
                / (previous.y - current.y)
                + current.x;
            if point.x < crossing_x {
                inside = !inside;
            }
        }
        previous = *current;
    }
    inside
}

/// Freehand lasso over the scatter. Vertices are recorded while dragging; the
/// selection is the closed polygon, recomputed live so the user sees it close.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Lasso {
    pub vertices: Vec<PlanePoint>,
    pub active: bool,
}

/// Drag vertices closer than this are dropped so a slow drag does not build
/// thousands of points.
pub const LASSO_MIN_STEP: f64 = 0.01;

impl Lasso {
    pub fn begin(&mut self, point: PlanePoint) {
        self.vertices.clear();
        self.vertices.push(point);
        self.active = true;
    }

    pub fn extend(&mut self, point: PlanePoint) {
        if !self.active {
            return;
        }
        if let Some(last) = self.vertices.last()
            && (last.x - point.x).hypot(last.y - point.y) < LASSO_MIN_STEP
        {
            return;
        }
        self.vertices.push(point);
    }

    /// Ends the drag. Keeps the lasso when it encloses an area; otherwise
    /// clears it so a click leaves the previous selection alone.
    pub fn finish(&mut self) -> bool {
        self.active = false;
        if self.vertices.len() >= 3 {
            true
        } else {
            self.vertices.clear();
            false
        }
    }

    pub fn clear(&mut self) {
        self.vertices.clear();
        self.active = false;
    }

    pub fn is_enclosing(&self) -> bool {
        self.vertices.len() >= 3
    }

    pub fn selection(&self, points: &[PcaPoint2d], scale: &ScatterScale) -> Vec<String> {
        if !self.is_enclosing() {
            return Vec::new();
        }
        points
            .iter()
            .filter(|point| {
                scale
                    .place(point.x, point.y)
                    .is_some_and(|placed| point_in_polygon(placed, &self.vertices))
            })
            .map(|point| point.id.clone())
            .collect()
    }
}

/// Stable colour assignment: labels are sorted and cycle through the palette
/// by their position, so the same label keeps its colour between renders.
pub fn label_color_indices(points: &[PcaPoint2d]) -> std::collections::BTreeMap<String, usize> {
    let mut labels: Vec<&str> = points
        .iter()
        .filter_map(|point| point.label.as_deref())
        .collect();
    labels.sort_unstable();
    labels.dedup();
    labels
        .into_iter()
        .enumerate()
        .map(|(index, label)| (label.to_owned(), index))
        .collect()
}

/// Most points painted in the scatter plot. Larger samples are thinned
/// evenly for drawing only; selection, statistics and the points grid keep
/// every point.
pub const MAX_SCATTER_POINTS: usize = 4_000;

/// Indices of `len` points to paint: all of them up to `cap`, otherwise an
/// even stride across the sample so its overall shape survives. Points for
/// which `keep` is true are always included, in index order.
pub fn scatter_paint_indices(len: usize, cap: usize, keep: impl Fn(usize) -> bool) -> Vec<usize> {
    if len <= cap {
        return (0..len).collect();
    }
    let cap = cap.max(1);
    let mut picked: Vec<usize> = (0..cap).map(|slot| slot * len / cap).collect();
    let mut next = 0;
    let mut extra = Vec::new();
    for index in 0..len {
        while next < picked.len() && picked[next] < index {
            next += 1;
        }
        if keep(index) && picked.get(next) != Some(&index) {
            extra.push(index);
        }
    }
    picked.extend(extra);
    picked.sort_unstable();
    picked
}

/// The Profile tab's opening sentence, from the report alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileVerdict {
    /// The scan read no rows.
    Empty,
    Clean {
        vectors: usize,
        dimensions: usize,
        checks: usize,
    },
    /// Anomaly kinds with a non-zero count, in table order.
    Found {
        vectors: usize,
        dimensions: usize,
        checks: usize,
        found: Vec<(AnomalyKind, usize)>,
    },
}

pub fn profile_verdict(report: &EmbeddingProfileReport) -> ProfileVerdict {
    if report.scanned_rows == 0 {
        return ProfileVerdict::Empty;
    }
    let rows = anomaly_rows(report);
    let checks = rows.len();
    let found: Vec<(AnomalyKind, usize)> = rows
        .iter()
        .filter(|row| row.count > 0)
        .map(|row| (row.kind, row.count))
        .collect();
    if found.is_empty() {
        ProfileVerdict::Clean {
            vectors: report.scanned_rows,
            dimensions: report.expected_dimensions,
            checks,
        }
    } else {
        ProfileVerdict::Found {
            vectors: report.scanned_rows,
            dimensions: report.expected_dimensions,
            checks,
            found,
        }
    }
}

/// Indexes of the anomaly rows the table lists: every check when asked
/// for, otherwise only the ones that found something (the rest collapse
/// into one "none found" line).
pub fn visible_anomaly_rows(rows: &[AnomalyRow], show_all: bool) -> Vec<usize> {
    rows.iter()
        .enumerate()
        .filter(|(_, row)| show_all || row.count > 0)
        .map(|(index, _)| index)
        .collect()
}

/// Semantic colour role for each [`VersionPointStatus`] on the 2D scatter
/// version-diff overlay. Mapped to theme colours at paint time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VersionOverlayColorRole {
    Moved,
    Added,
    Removed,
    Unchanged,
}

pub const fn version_status_color_role(status: VersionPointStatus) -> VersionOverlayColorRole {
    match status {
        VersionPointStatus::Moved => VersionOverlayColorRole::Moved,
        VersionPointStatus::OnlyInCompare => VersionOverlayColorRole::Added,
        VersionPointStatus::OnlyInBase => VersionOverlayColorRole::Removed,
        VersionPointStatus::Unchanged => VersionOverlayColorRole::Unchanged,
    }
}

/// Summary statistics for the Version A vs Version B scatter overlay legend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VersionOverlayStats {
    pub base_version: u64,
    pub compare_version: u64,
    pub moved_count: usize,
    pub unchanged_count: usize,
    pub added_count: usize,
    pub removed_count: usize,
    pub mean_displacement: f32,
    pub max_displacement: f32,
}

impl VersionOverlayStats {
    pub fn from_report(report: &VersionOverlayReport) -> Self {
        let mut moved_count = 0usize;
        let mut unchanged_count = 0usize;
        let mut added_count = 0usize;
        let mut removed_count = 0usize;
        for point in &report.points {
            match point.status {
                VersionPointStatus::Moved => moved_count += 1,
                VersionPointStatus::Unchanged => unchanged_count += 1,
                VersionPointStatus::OnlyInCompare => added_count += 1,
                VersionPointStatus::OnlyInBase => removed_count += 1,
            }
        }
        Self {
            base_version: report.base_version,
            compare_version: report.compare_version,
            moved_count,
            unchanged_count,
            added_count,
            removed_count,
            mean_displacement: report.mean_displacement,
            max_displacement: report.max_displacement,
        }
    }
}

/// One version-diff overlay point placed into normalized `[0, 1]` scatter
/// plane coordinates.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedOverlayPoint {
    pub key: String,
    pub status: VersionPointStatus,
    pub color_role: VersionOverlayColorRole,
    pub from_plane: PlanePoint,
    pub to_plane: Option<PlanePoint>,
    pub x_a: f32,
    pub y_a: f32,
    pub x_b: Option<f32>,
    pub y_b: Option<f32>,
    pub displacement: Option<f32>,
    pub cosine_drift: Option<f32>,
}

/// Projects every finite point in `report` onto `scale` for painting and hit
/// testing on the 2D scatter canvas.
pub fn project_version_overlay(
    report: &VersionOverlayReport,
    scale: &ScatterScale,
) -> Vec<ProjectedOverlayPoint> {
    report
        .points
        .iter()
        .filter_map(|point| {
            let from_plane = scale.place(f64::from(point.x_a), f64::from(point.y_a))?;
            let to_plane = match (point.x_b, point.y_b) {
                (Some(xb), Some(yb)) => scale.place(f64::from(xb), f64::from(yb)),
                _ => None,
            };
            Some(ProjectedOverlayPoint {
                key: point.key.clone(),
                status: point.status,
                color_role: version_status_color_role(point.status),
                from_plane,
                to_plane,
                x_a: point.x_a,
                y_a: point.y_a,
                x_b: point.x_b,
                y_b: point.y_b,
                displacement: point.displacement,
                cosine_drift: point.cosine_drift,
            })
        })
        .collect()
}

/// Classification of a plotted scatter point for click-to-inspect priority and
/// inspection badge display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScatterPointCategory {
    MissedByAnn,
    Outlier,
    Duplicate,
    VersionDrift,
    Normal,
}

impl ScatterPointCategory {
    /// Lower rank wins when multiple points fall within the click radius.
    pub const fn hit_priority(self) -> u8 {
        match self {
            Self::MissedByAnn => 0,
            Self::Outlier => 1,
            Self::Duplicate => 2,
            Self::VersionDrift => 3,
            Self::Normal => 4,
        }
    }

    pub const fn label_key(self) -> &'static str {
        match self {
            Self::MissedByAnn => "lance.observatory.point_category_missed_by_ann",
            Self::Outlier => "lance.observatory.point_category_outlier",
            Self::Duplicate => "lance.observatory.point_category_duplicate",
            Self::VersionDrift => "lance.observatory.point_category_version_drift",
            Self::Normal => "lance.observatory.point_category_normal",
        }
    }
}

/// A point clicked on the 2D scatter canvas for inspection and hand-off.
#[derive(Debug, Clone, PartialEq)]
pub struct SelectedScatterPoint {
    pub row_id: String,
    pub category: ScatterPointCategory,
    pub plane: PlanePoint,
    pub x: f64,
    pub y: f64,
    pub norm: Option<f64>,
    pub label: Option<String>,
    pub displacement: Option<f32>,
    pub cosine_drift: Option<f32>,
    pub duplicate_partner_id: Option<String>,
    pub query_vector: Option<Vec<f32>>,
}

/// Screen-space candidate passed to [`hit_test_scatter`].
#[derive(Debug, Clone, PartialEq)]
pub struct HitCandidate {
    pub row_id: String,
    pub category: ScatterPointCategory,
    pub screen_x: f32,
    pub screen_y: f32,
    pub plane: PlanePoint,
    pub x: f64,
    pub y: f64,
    pub norm: Option<f64>,
    pub label: Option<String>,
    pub displacement: Option<f32>,
    pub cosine_drift: Option<f32>,
    pub duplicate_partner_id: Option<String>,
}

/// Finds the best plotted point within `radius_px` of `(click_x, click_y)`,
/// prioritizing higher-signal categories (missed-by-ANN, outliers, duplicates,
/// version drift) before breaking ties by shortest screen distance.
pub fn hit_test_scatter(
    candidates: &[HitCandidate],
    click_x: f32,
    click_y: f32,
    radius_px: f32,
    query_vector: Option<Vec<f32>>,
) -> Option<SelectedScatterPoint> {
    if !click_x.is_finite() || !click_y.is_finite() || !radius_px.is_finite() || radius_px <= 0.0 {
        return None;
    }
    let max_dist_sq = radius_px * radius_px;
    let best = candidates
        .iter()
        .filter(|c| c.screen_x.is_finite() && c.screen_y.is_finite())
        .filter_map(|c| {
            let dx = c.screen_x - click_x;
            let dy = c.screen_y - click_y;
            let dist_sq = dx * dx + dy * dy;
            (dist_sq <= max_dist_sq).then_some((c, dist_sq))
        })
        .min_by(|(a, dist_a), (b, dist_b)| {
            a.category
                .hit_priority()
                .cmp(&b.category.hit_priority())
                .then_with(|| dist_a.total_cmp(dist_b))
        })?;
    let (candidate, _) = best;
    Some(SelectedScatterPoint {
        row_id: candidate.row_id.clone(),
        category: candidate.category,
        plane: candidate.plane,
        x: candidate.x,
        y: candidate.y,
        norm: candidate.norm,
        label: candidate.label.clone(),
        displacement: candidate.displacement,
        cosine_drift: candidate.cosine_drift,
        duplicate_partner_id: candidate.duplicate_partner_id.clone(),
        query_vector,
    })
}

/// Maps each duplicate example ID in `report.duplicate_groups` to another ID
/// from the same duplicate group so click-to-inspect can name a partner.
pub fn duplicate_partner_map(
    report: &EmbeddingProfileReport,
) -> std::collections::BTreeMap<String, String> {
    let mut partners = std::collections::BTreeMap::new();
    for group in &report.duplicate_groups {
        if group.example_ids.len() < 2 {
            continue;
        }
        for (index, id) in group.example_ids.iter().enumerate() {
            if let Some(partner) = group
                .example_ids
                .iter()
                .enumerate()
                .find(|(other_idx, other_id)| *other_idx != index && *other_id != id)
                .map(|(_, other_id)| other_id)
            {
                partners
                    .entry(id.clone())
                    .or_insert_with(|| partner.clone());
            }
        }
    }
    partners
}

/// Payload handed to Retrieval Detective when the user clicks "Send to
/// Detective" from the selected scatter point inspector bar.
#[derive(Debug, Clone, PartialEq)]
pub struct DetectiveHandoffPayload {
    pub row_id: String,
    pub id_column: String,
    pub vector_column: Option<String>,
    pub query_vector: Option<Vec<f32>>,
}

/// Builds the Send-to-Detective handoff payload for a selected scatter point
/// using the active observatory form's ID and vector column selections.
pub fn build_detective_handoff(
    selected: &SelectedScatterPoint,
    form: &ObservatoryForm,
) -> DetectiveHandoffPayload {
    DetectiveHandoffPayload {
        row_id: selected.row_id.clone(),
        id_column: form.id_column.clone().unwrap_or_else(|| "id".to_owned()),
        vector_column: form.vector_column.clone(),
        query_vector: selected.query_vector.clone(),
    }
}

#[cfg(test)]
#[path = "observatory_model_tests.rs"]
mod tests;
