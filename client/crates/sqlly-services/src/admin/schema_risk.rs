//! How much deploying a schema difference can hurt, judged from what kind of
//! difference it is. Schema Compare refines `Unknown` with its optional model
//! pass; Drift Guard refines it from the columns.

use crate::admin::schema_plan::{ComparedDifference, DifferenceStatus};

/// How much a difference can hurt when deployed, riskiest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Risk {
    /// Deploying drops a table or column that exists only in the target.
    DataLoss,
    /// Callers that depend on the current name or shape stop working.
    Breaking,
    /// A human must look: the compare itself flagged it, or the model was
    /// not confident.
    Review,
    /// Not yet classified: a changed definition awaiting the optional
    /// decision-model pass.
    Unknown,
    /// Additive; nothing existing is removed or narrowed.
    Safe,
    /// Whitespace, comments, or formatting only.
    Cosmetic,
}

impl Risk {
    /// Sort key: riskiest first. `Unknown` sits between `Review` and `Safe`
    /// so unassessed changes are never buried below known-safe rows.
    pub fn rank(self) -> u8 {
        match self {
            Risk::DataLoss => 0,
            Risk::Breaking => 1,
            Risk::Review => 2,
            Risk::Unknown => 3,
            Risk::Safe => 4,
            Risk::Cosmetic => 5,
        }
    }
}

/// The risk a difference carries from its status alone, before any model
/// pass. Deterministic and total: every difference gets a risk.
pub fn base_risk(difference: &ComparedDifference) -> Risk {
    match &difference.status {
        // Deploy (with drops enabled) would drop the object from the target.
        // Dropping a table loses rows; dropping anything else breaks whatever
        // referenced it but destroys no data.
        DifferenceStatus::ExtraInTarget => {
            let kind = difference.object.kind.to_ascii_uppercase();
            if kind.contains("TABLE") || kind.contains("COLUMN") {
                Risk::DataLoss
            } else {
                Risk::Breaking
            }
        }
        // Deploy creates the object in the target: purely additive.
        DifferenceStatus::MissingInTarget => Risk::Safe,
        DifferenceStatus::ManualReview | DifferenceStatus::Unsupported => Risk::Review,
        // The rename script changes a name callers may depend on.
        DifferenceStatus::Renamed { .. } => Risk::Breaking,
        // A definition change needs the definitions read to be judged.
        DifferenceStatus::Changed => Risk::Unknown,
    }
}

/// The order the grid shows differences in: riskiest first, then by object
/// identity so the order is stable. Returns indices into `differences`; the
/// slices themselves are never reordered, so deploy keeps reading the
/// original vector untouched.
pub fn display_order(risks: &[Risk], differences: &[ComparedDifference]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..differences.len()).collect();
    order.sort_by(|&a, &b| {
        let rank_a = risks.get(a).copied().unwrap_or(Risk::Unknown).rank();
        let rank_b = risks.get(b).copied().unwrap_or(Risk::Unknown).rank();
        rank_a.cmp(&rank_b).then_with(|| {
            let object_a = &differences[a].object;
            let object_b = &differences[b].object;
            (&object_a.schema, &object_a.name, &object_a.kind).cmp(&(
                &object_b.schema,
                &object_b.name,
                &object_b.kind,
            ))
        })
    });
    order
}
