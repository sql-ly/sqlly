//! Fabric Studio workbench state, kept free of GPUI so it is unit-tested
//! directly. Nothing here holds translated text: failures and labels are
//! typed and translated at render time.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use sqlly_fabric::definition::{DecodedDefinition, decode_definition};
use sqlly_fabric::drift::DriftReport;
use sqlly_fabric::jobs::{JobInstance, JobStatus};
use sqlly_fabric::lineage::{DependencyEdge, Direction, LineageGraph, LineageRow};
use sqlly_fabric::rest::ApiError;

use super::run_view::RunViewState;
use sqlly_fabric::snapshot::{
    DefinitionStatus, ItemChange, ItemDiff, Snapshot, SnapshotDiff, build_snapshot, snapshot_item,
};
use sqlly_fabric::{
    Environment, FactSource, Inventory, Item, ItemIndex, ItemType, LabelSource, ListingFailure,
    ResourceKey, Workspace,
};

/// Largest single definition part decoded for display.
pub const MAX_PART_BYTES: usize = 5 * 1024 * 1024;
/// Line budget for one part diff in the snapshot comparison.
pub const MAX_DIFF_LINES: usize = 4000;
/// Lineage walk depth shown by default.
pub const LINEAGE_DEPTH: usize = 6;

/// Sample snapshots carry these sentinel labels; the view translates them.
pub const SAMPLE_BEFORE_LABEL: &str = "sample:yesterday";
pub const SAMPLE_AFTER_LABEL: &str = "sample:now";
/// Most drift tables chosen with a segmented control; more use a select.
pub const DRIFT_SEGMENTED_MAX: usize = 4;

/// How the Schema drift header lays out at the pane's width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DriftHeaderLayout {
    /// Tables as a segmented control (else a select).
    pub segmented: bool,
    /// "Query in SQL tab" as an icon button so it stays on the header row.
    pub compact_sql_button: bool,
}

/// Widths (in pixels) the drift header has to place.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DriftHeaderWidths {
    /// Usable header width; 0 before the pane was first measured.
    pub available: f32,
    pub title: f32,
    /// The segmented control with every table in it.
    pub segmented: f32,
    pub select: f32,
    pub sql_button: f32,
    pub gap: f32,
}

/// Segmented while every table fits on its own row (and there are at most
/// [`DRIFT_SEGMENTED_MAX`]), so the selected segment is never clipped; the
/// SQL button turns into an icon when the full label would wrap onto a row
/// of its own. Before the first measurement it assumes enough room.
pub fn drift_header_layout(tables: usize, w: DriftHeaderWidths) -> DriftHeaderLayout {
    if w.available <= 0.0 {
        return DriftHeaderLayout {
            segmented: tables <= DRIFT_SEGMENTED_MAX,
            compact_sql_button: false,
        };
    }
    let segmented = tables <= DRIFT_SEGMENTED_MAX && w.segmented <= w.available;
    let chooser = if segmented { w.segmented } else { w.select };
    // The chooser shares the title's row when both fit; otherwise it wraps
    // and the button competes for the chooser's row.
    let row = if w.title + w.gap + chooser <= w.available {
        w.title + w.gap + chooser
    } else {
        chooser
    };
    DriftHeaderLayout {
        segmented,
        compact_sql_button: row + w.gap + w.sql_button > w.available,
    }
}

/// Drift tables in the order the select lists them: tables with
/// differences first (most first), then clean ones, each in report order.
pub fn drift_select_order(targets: &[DriftTarget]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..targets.len()).collect();
    order.sort_by_key(|&ix| std::cmp::Reverse(targets[ix].report.difference_count()));
    order
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Section {
    Inventory,
    Definition,
    Drift,
    Snapshots,
    Runs,
    Lineage,
    Health,
    /// Workspace access, OneLake data access roles, connections and gateways.
    Access,
    Environments,
    // Sections with their own file under `panels/`.
    Discover,
    Schema,
    Monitor,
    Capacity,
    OneLake,
    DevOps,
    Governance,
    Agents,
    Models,
}

/// A heading of the section rail and the sections under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionGroup {
    pub label_key: &'static str,
    pub sections: &'static [Section],
}

impl Section {
    /// The rail from top to bottom. The first nine of [`Section::ALL`] keep
    /// their relative order, so their shortcut numbers rise down the rail.
    pub const GROUPS: [SectionGroup; 6] = [
        SectionGroup {
            label_key: "fabric_studio.nav_group.catalog",
            sections: &[Section::Inventory, Section::Discover, Section::Definition],
        },
        SectionGroup {
            label_key: "fabric_studio.nav_group.changes",
            sections: &[Section::Drift, Section::Snapshots, Section::Schema],
        },
        SectionGroup {
            label_key: "fabric_studio.nav_group.operations",
            sections: &[Section::Runs, Section::Monitor, Section::Capacity],
        },
        SectionGroup {
            label_key: "fabric_studio.nav_group.data",
            sections: &[
                Section::Lineage,
                Section::Health,
                Section::OneLake,
                Section::Models,
                Section::Agents,
            ],
        },
        SectionGroup {
            label_key: "fabric_studio.nav_group.security",
            sections: &[Section::Access, Section::Governance],
        },
        SectionGroup {
            label_key: "fabric_studio.nav_group.delivery",
            sections: &[Section::Environments, Section::DevOps],
        },
    ];

    /// Shortcut order: Alt+1 to Alt+9 open the first nine.
    pub const ALL: [Section; 18] = [
        Section::Inventory,
        Section::Definition,
        Section::Drift,
        Section::Snapshots,
        Section::Runs,
        Section::Lineage,
        Section::Health,
        Section::Access,
        Section::Environments,
        Section::Discover,
        Section::Schema,
        Section::Monitor,
        Section::Capacity,
        Section::OneLake,
        Section::DevOps,
        Section::Governance,
        Section::Agents,
        Section::Models,
    ];

    pub fn label_key(self) -> &'static str {
        match self {
            Section::Inventory => "fabric_studio.nav.inventory",
            Section::Definition => "fabric_studio.nav.definition",
            Section::Drift => "fabric_studio.nav.drift",
            Section::Snapshots => "fabric_studio.nav.snapshots",
            Section::Runs => "fabric_studio.nav.runs",
            Section::Lineage => "fabric_studio.nav.lineage",
            Section::Health => "fabric_studio.nav.health",
            Section::Access => "fabric_studio.nav.access",
            Section::Environments => "fabric_studio.environments.nav",
            Section::Discover => "fabric_studio.discover.nav",
            Section::Schema => "fabric_studio.schema.nav",
            Section::Monitor => "fabric_studio.monitor.nav",
            Section::Capacity => "fabric_studio.capacity.nav",
            Section::OneLake => "fabric_studio.onelake_ops.nav",
            Section::DevOps => "fabric_studio.devops.nav",
            Section::Governance => "fabric_studio.governance.nav",
            Section::Agents => "fabric_studio.agents.nav",
            Section::Models => "fabric_studio.models.nav",
        }
    }

    /// The section Alt+`digit` opens.
    pub fn for_digit(digit: usize) -> Option<Self> {
        (1..=9)
            .contains(&digit)
            .then(|| Self::ALL.get(digit - 1).copied())
            .flatten()
    }

    /// The digit of the section's shortcut, for the first nine.
    pub fn digit(self) -> Option<usize> {
        (1..=9).find(|digit| Self::for_digit(*digit) == Some(self))
    }

    /// Where the section is among the rail's rows, headings counted.
    pub fn rail_row(self) -> usize {
        let mut row = 0;
        for group in Self::GROUPS {
            if let Some(at) = group.sections.iter().position(|s| *s == self) {
                return row + 1 + at;
            }
            row += 1 + group.sections.len();
        }
        0
    }

    fn step(self, by: usize) -> Self {
        let order: Vec<Self> = Self::GROUPS
            .iter()
            .flat_map(|g| g.sections.iter().copied())
            .collect();
        let i = order.iter().position(|s| *s == self).unwrap_or(0);
        order[(i + by) % order.len()]
    }

    /// The section below in the rail, then the first again.
    pub fn next(self) -> Self {
        self.step(1)
    }

    pub fn prev(self) -> Self {
        self.step(Self::ALL.len() - 1)
    }
}

/// Why something could not be loaded. Translated at render time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    Api(ApiError),
    /// The Entra account's refresh token expired; sign in again.
    SignInRequired,
    AccountNotRegistered,
    /// Token minting failed (consent, network); message from the provider.
    Token(String),
    /// Item type has no documented operation for this.
    NotSupported,
    /// This live operation is not available in this build yet.
    NotAvailableLive,
}

/// How loud a failure is: its glyph and colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    /// Not an error: the operation does not exist here.
    Info,
    /// Recoverable by waiting, signing in, or asking for access.
    Warning,
    Error,
}

/// The one action a failure offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureAction {
    /// Re-run whatever failed.
    Retry,
    /// Open Entra accounts to sign in or add the account.
    ManageAccounts,
    None,
}

impl Failure {
    pub fn severity(&self) -> Severity {
        match self {
            Failure::NotSupported
            | Failure::NotAvailableLive
            | Failure::Api(ApiError::Unsupported { .. }) => Severity::Info,
            Failure::SignInRequired
            | Failure::AccountNotRegistered
            | Failure::Api(
                ApiError::Throttled { .. }
                | ApiError::OperationPending { .. }
                | ApiError::Forbidden { .. }
                | ApiError::NotFound { .. },
            ) => Severity::Warning,
            Failure::Token(_) | Failure::Api(_) => Severity::Error,
        }
    }

    pub fn action(&self) -> FailureAction {
        match self {
            Failure::SignInRequired | Failure::AccountNotRegistered => {
                FailureAction::ManageAccounts
            }
            _ if self.severity() == Severity::Info => FailureAction::None,
            _ => FailureAction::Retry,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Load<T> {
    NotLoaded,
    Loading,
    Ready(T),
    Failed(Failure),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Load::Ready(v) => Some(v),
            _ => None,
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self, Load::Loading)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Nothing loaded yet.
    Idle,
    Sample,
    /// Signed in with an Entra account (display name only).
    Live {
        account: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunFilter {
    All,
    Failed,
    Active,
}

/// How a change-count filter chip in the snapshot comparison is drawn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChipState {
    /// The filter in force: filled, clickable to clear.
    Active,
    /// Has items: clickable to filter.
    Available,
    /// Zero items and not active: dimmed, not clickable.
    Empty,
}

/// Change kinds in chip order. Unchanged comes last and is drawn apart:
/// it is the one chip that lists items that did not change.
pub const CHIP_ORDER: [ItemChange; 7] = [
    ItemChange::Added,
    ItemChange::Removed,
    ItemChange::Renamed,
    ItemChange::Modified,
    ItemChange::Inaccessible,
    ItemChange::NotCompared,
    ItemChange::Unchanged,
];

impl ChipState {
    /// The "All changes" chip: active while no filter is set.
    pub fn all(active: Option<ItemChange>) -> Self {
        if active.is_none() {
            Self::Active
        } else {
            Self::Available
        }
    }

    pub fn of(change: ItemChange, count: usize, active: Option<ItemChange>) -> Self {
        if active == Some(change) {
            Self::Active
        } else if count > 0 {
            Self::Available
        } else {
            Self::Empty
        }
    }
}

/// One table checked by the drift detective.
#[derive(Clone, Debug, PartialEq)]
pub struct DriftTarget {
    pub lakehouse: ResourceKey,
    pub report: DriftReport,
}

/// How far each background sweep got, as `(done, total)`. One slot per
/// operation, so two sweeps running at once never show each other's count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpProgress {
    pub capture: Option<(usize, usize)>,
    pub runs: Option<(usize, usize)>,
    pub schedules: Option<(usize, usize)>,
    pub lineage: Option<(usize, usize)>,
}

/// A snapshot comparison to compute away from the UI thread: the chosen
/// pair and what [`StudioState::apply_diff`] needs to tell whether the
/// pair is still the one on show when the result arrives.
pub struct DiffJob {
    pub rev: u64,
    pub before: Arc<Snapshot>,
    pub after: Arc<Snapshot>,
    pub pairs: BTreeMap<String, String>,
}

impl DiffJob {
    pub fn run(&self) -> SnapshotDiff {
        sqlly_fabric::snapshot::diff_paired(&self.before, &self.after, MAX_DIFF_LINES, &self.pairs)
    }
}

pub struct StudioState {
    pub section: Section,
    pub mode: Mode,
    /// Read freely; replace through [`Self::set_inventory`], which keeps
    /// the item index and the revision in step.
    pub inventory: Load<Inventory>,
    /// Item positions of `inventory`, for per-row lookups ([`Self::item`]).
    item_index: ItemIndex,
    /// The inventory's items again, shared with the background thread that
    /// builds lineage, so each rebuild hands over a pointer rather than a
    /// copy of every item. Made once per inventory (see
    /// [`Self::share_items`]).
    shared_items: Option<Arc<Vec<Item>>>,
    /// Bumped whenever the inventory is replaced; views key their derived
    /// lists and pickers on it.
    pub inv_rev: u64,
    pub filter: String,
    pub selected: Option<ResourceKey>,
    /// Read freely; change through [`Self::set_definition`] and
    /// [`Self::remove_definition`], which bump `defs_rev`.
    pub definitions: BTreeMap<ResourceKey, Load<Arc<DecodedDefinition>>>,
    /// Bumped whenever a definition is recorded or forgotten.
    pub defs_rev: u64,
    pub selected_part: Option<String>,
    /// Keyboard cursor in Definition's "sample items with a definition"
    /// list; Enter opens it.
    pub sample_item_cursor: Option<ResourceKey>,
    /// Definition content wraps long lines instead of scrolling sideways.
    pub definition_wrap: bool,
    /// Read freely; replace through [`Self::set_drift_targets`], which
    /// keeps the chosen table chosen when the list is rebuilt.
    pub drift: Load<Vec<DriftTarget>>,
    /// Index of the chosen table in `drift`. Only meaningful for the list
    /// it was set against: [`Self::set_drift_targets`] moves it with its
    /// table (lakehouse and table name) when the list changes.
    pub selected_table: usize,
    /// Bumped whenever the drift targets or their reports change.
    pub drift_rev: u64,
    /// Append-only within one load, so `before` and `after` stay valid
    /// indexes. (A snapshot's `id` is a content hash: two captures of an
    /// unchanged workspace share it, so it cannot name one of them.)
    pub snapshots: Vec<Arc<Snapshot>>,
    /// Bumped whenever a snapshot is added.
    pub snap_rev: u64,
    pub before: Option<usize>,
    pub after: Option<usize>,
    pub diff: Option<SnapshotDiff>,
    /// Live data: the comparison is computed off the UI thread. While
    /// set, choosing a pair leaves `diff` empty and `diff_pending` set
    /// until [`Self::apply_diff`] delivers it.
    pub defer_diff: bool,
    /// A pair is chosen and its comparison is being computed.
    pub diff_pending: bool,
    /// Bumped on every pair change, so a comparison of an earlier pair is
    /// dropped when it arrives.
    pub diff_rev: u64,
    pub expanded_diffs: BTreeSet<usize>,
    /// Snapshot comparison narrowed to one kind of change; `None` lists
    /// every changed item.
    pub change_filter: Option<ItemChange>,
    /// Folded runs of unchanged diff lines the user opened, as
    /// `(item index, part index, first line of the run)`.
    pub expanded_folds: BTreeSet<(usize, usize, usize)>,
    pub capture: Load<()>,
    /// Read freely; replace through [`Self::set_runs`].
    pub runs: Load<Vec<JobInstance>>,
    /// Bumped whenever the run list is replaced.
    pub runs_rev: u64,
    pub run_filter: RunFilter,
    /// Job runs narrowed to one item; `None` shows every item.
    pub run_item: Option<ResourceKey>,
    pub selected_run: Option<String>,
    /// Keyboard cursor in the Job runs list; Enter opens or closes its
    /// detail.
    pub run_cursor: Option<String>,
    /// Keyboard cursor in the snapshot comparison, as an index into
    /// `diff.items`; Enter expands its diff.
    pub diff_cursor: Option<usize>,
    /// Item the inspector jumped away from, so the destination section can
    /// offer a way back to it in Workspaces.
    pub back_to: Option<ResourceKey>,
    pub lineage: LineageGraph,
    pub lineage_direction: Direction,
    /// Keyboard cursor in the Lineage list (of `lineage_direction`); Enter
    /// re-roots on it.
    pub lineage_cursor: Option<ResourceKey>,
    /// Items Lineage was rooted on before each re-root, oldest first: the
    /// breadcrumb trail Back walks. Valid only while the selection is still
    /// `lineage_trail_at`.
    pub lineage_trail: Vec<ResourceKey>,
    /// The item the last re-root led to.
    pub lineage_trail_at: Option<ResourceKey>,
    /// Lineage seen in pipeline runs (live): what each pipeline's latest
    /// successful run touched.
    pub observed: Vec<sqlly_fabric::lineage::DependencyEdge>,
    /// How far the running capture, runs, schedules and lineage sweeps
    /// got, shown as "n of m".
    pub progress: OpProgress,
    /// Live data set aside while the sample tenant is open, restored by
    /// [`Self::leave_sample`].
    pub before_sample: Option<Box<StudioState>>,
    /// Job runs scope, period, kept history and schedules.
    pub run_view: RunViewState,
    /// Delta logs read per lakehouse (Table health, live Schema drift).
    pub health: super::table_health::HealthState,
    /// Access and connections section.
    pub access: super::access_state::AccessState,
    /// Deployment pipelines, stage comparison and cross-environment findings.
    pub envs: super::environments::EnvState,
}

impl Default for StudioState {
    fn default() -> Self {
        Self::new()
    }
}

impl StudioState {
    pub fn new() -> Self {
        Self {
            section: Section::Inventory,
            mode: Mode::Idle,
            inventory: Load::NotLoaded,
            item_index: ItemIndex::default(),
            shared_items: None,
            inv_rev: 0,
            filter: String::new(),
            selected: None,
            definitions: BTreeMap::new(),
            defs_rev: 0,
            selected_part: None,
            sample_item_cursor: None,
            definition_wrap: false,
            drift: Load::NotLoaded,
            selected_table: 0,
            drift_rev: 0,
            snapshots: Vec::new(),
            snap_rev: 0,
            before: None,
            after: None,
            diff: None,
            defer_diff: false,
            diff_pending: false,
            diff_rev: 0,
            expanded_diffs: BTreeSet::new(),
            change_filter: None,
            expanded_folds: BTreeSet::new(),
            capture: Load::NotLoaded,
            runs: Load::NotLoaded,
            runs_rev: 0,
            run_filter: RunFilter::All,
            run_item: None,
            selected_run: None,
            run_cursor: None,
            diff_cursor: None,
            back_to: None,
            lineage: LineageGraph::new(),
            lineage_direction: Direction::Upstream,
            lineage_cursor: None,
            lineage_trail: Vec::new(),
            lineage_trail_at: None,
            observed: Vec::new(),
            progress: OpProgress::default(),
            before_sample: None,
            run_view: RunViewState::default(),
            health: Default::default(),
            access: super::access_state::AccessState::default(),
            envs: Default::default(),
        }
    }

    pub fn is_sample(&self) -> bool {
        self.mode == Mode::Sample
    }

    /// Drops everything identity-bound (spec FST-001: a tenant or account
    /// switch must not leak earlier data).
    pub fn reset_for(&mut self, mode: Mode) {
        let section = self.section;
        let revs = self.revs();
        *self = Self::new();
        self.section = section;
        self.mode = mode;
        self.bump_revs_past(revs);
    }

    fn revs(&self) -> [u64; 6] {
        [
            self.inv_rev,
            self.drift_rev,
            self.snap_rev,
            self.runs_rev,
            self.diff_rev,
            self.defs_rev,
        ]
    }

    /// Revisions only ever grow, also across a reset or a swap with the
    /// state set aside for the sample: a view comparing them never takes
    /// new data for the data it last drew.
    fn bump_revs_past(&mut self, other: [u64; 6]) {
        let mine = self.revs();
        let next = |a: u64, b: u64| a.max(b) + 1;
        self.inv_rev = next(mine[0], other[0]);
        self.drift_rev = next(mine[1], other[1]);
        self.snap_rev = next(mine[2], other[2]);
        self.runs_rev = next(mine[3], other[3]);
        self.diff_rev = next(mine[4], other[4]);
        self.defs_rev = next(mine[5], other[5]);
    }

    /// Records what reading `key`'s definition came to.
    pub fn set_definition(&mut self, key: ResourceKey, load: Load<Arc<DecodedDefinition>>) {
        self.definitions.insert(key, load);
        self.defs_rev += 1;
    }

    /// Forgets `key`'s definition, so it can be read again.
    pub fn remove_definition(&mut self, key: &ResourceKey) {
        if self.definitions.remove(key).is_some() {
            self.defs_rev += 1;
        }
    }

    /// Replaces the inventory, its item index and its revision together.
    pub fn set_inventory(&mut self, inventory: Load<Inventory>) {
        self.item_index = inventory
            .ready()
            .map(Inventory::item_index)
            .unwrap_or_default();
        self.inventory = inventory;
        self.shared_items = None;
        self.inv_rev += 1;
    }

    /// Replaces the inventory with one whose items were already copied for
    /// sharing, off the UI thread.
    pub fn set_inventory_shared(&mut self, inventory: Inventory, items: Arc<Vec<Item>>) {
        self.set_inventory(Load::Ready(inventory));
        self.shared_items = Some(items);
    }

    /// The loaded inventory's items for a background thread. The same
    /// allocation every time until the inventory is replaced; `None` with
    /// no inventory.
    pub fn share_items(&mut self) -> Option<Arc<Vec<Item>>> {
        let inv = self.inventory.ready()?;
        if self.shared_items.is_none() {
            self.shared_items = Some(Arc::new(inv.items.clone()));
        }
        self.shared_items.clone()
    }

    /// The loaded item with `key`, without walking the item list.
    pub fn item(&self, key: &ResourceKey) -> Option<&Item> {
        let inv = self.inventory.ready()?;
        self.item_index.item(&inv.items, key)
    }

    /// Replaces the run list.
    pub fn set_runs(&mut self, runs: Load<Vec<JobInstance>>) {
        self.runs = runs;
        self.runs_rev += 1;
    }

    /// Replaces the drift tables. The chosen table stays chosen (by its
    /// lakehouse and table name) wherever it now sits in the list; when it
    /// is gone the first table is chosen.
    pub fn set_drift_targets(&mut self, targets: Vec<DriftTarget>) {
        let chosen = self
            .drift
            .ready()
            .and_then(|t| t.get(self.selected_table))
            .map(|t| (t.lakehouse.clone(), t.report.table.clone()));
        if let Some((lakehouse, table)) = chosen {
            self.selected_table = targets
                .iter()
                .position(|t| t.lakehouse == lakehouse && t.report.table == table)
                .unwrap_or(0);
        }
        self.drift = Load::Ready(targets);
        self.drift_rev += 1;
    }

    /// The drift reports changed in place (an endpoint read arrived).
    pub fn touch_drift(&mut self) {
        self.drift_rev += 1;
    }

    /// Leaves the sample tenant: back to the live data loaded before it,
    /// or to the empty first-open state.
    pub fn leave_sample(&mut self) {
        if !self.is_sample() {
            return;
        }
        let revs = self.revs();
        *self = match self.before_sample.take() {
            Some(live) => *live,
            None => Self::new(),
        };
        self.bump_revs_past(revs);
    }

    /// Requests that were in flight when this state was set aside never
    /// report back; show them as not loaded instead of loading forever.
    fn settle_loading(&mut self) {
        if self.inventory.is_loading() {
            self.set_inventory(Load::NotLoaded);
        }
        if self.drift.is_loading() {
            self.drift = Load::NotLoaded;
            self.drift_rev += 1;
        }
        if self.runs.is_loading() {
            self.set_runs(Load::NotLoaded);
        }
        // A comparison that was being computed is computed again when the
        // state comes back.
        if self.diff_pending {
            self.diff_rev += 1;
        }
        if self.capture.is_loading() {
            self.capture = Load::NotLoaded;
        }
        if self.run_view.schedules.is_loading() {
            self.run_view.schedules = Load::NotLoaded;
        }
        self.progress = OpProgress::default();
        self.access.settle_loading();
        self.envs.settle();
        self.definitions.retain(|_, d| !d.is_loading());
        self.defs_rev += 1;
        self.health.settle_loading();
    }

    pub fn selected_item(&self) -> Option<&Item> {
        self.item(self.selected.as_ref()?)
    }

    /// Workspaces with their items matching `filter` (name, id, type,
    /// description; case-insensitive). Workspaces whose name matches keep
    /// all their items. Empty groups are dropped unless the filter is empty.
    pub fn filtered_groups(&self) -> Vec<(&Workspace, Vec<&Item>)> {
        let Some(inv) = self.inventory.ready() else {
            return Vec::new();
        };
        let needle = self.filter.trim().to_lowercase();
        // One pass over the items, not one per workspace.
        let mut by_workspace: HashMap<&str, Vec<&Item>> = HashMap::new();
        for item in &inv.items {
            by_workspace
                .entry(item.key.workspace_id.as_str())
                .or_default()
                .push(item);
        }
        inv.workspaces
            .iter()
            .filter_map(|ws| {
                let ws_match =
                    !needle.is_empty() && ws.display_name.to_lowercase().contains(&needle);
                let mut items: Vec<&Item> = by_workspace
                    .get(ws.id.as_str())
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|item| needle.is_empty() || ws_match || item_matches(item, &needle))
                    .collect();
                // Stable, so items equal in type and name keep listing order.
                items.sort_by_cached_key(|i| (i.item_type.clone(), i.display_name.to_lowercase()));
                (needle.is_empty() || !items.is_empty() || ws_match).then_some((ws, items))
            })
            .collect()
    }

    pub fn select_item(&mut self, key: ResourceKey) {
        if self.selected.as_ref() != Some(&key) {
            self.selected_part = None;
        }
        // A lakehouse with drift tables opens Schema drift on its first
        // table, unless one of its tables is already chosen.
        if let Some(targets) = self.drift.ready()
            && targets
                .get(self.selected_table)
                .is_none_or(|t| t.lakehouse != key)
            && let Some(ix) = targets.iter().position(|t| t.lakehouse == key)
        {
            self.selected_table = ix;
        }
        self.selected = Some(key);
    }

    /// New Workspaces filter text. A selection the filter hides would leave
    /// the inspector acting on an item that is not in the list, so it moves
    /// to the first match, or to nothing when no item matches.
    pub fn set_filter(&mut self, filter: String) {
        self.filter = filter;
        self.reconcile_selection_with_filter();
    }

    fn reconcile_selection_with_filter(&mut self) {
        if self.filter.trim().is_empty() || self.inventory.ready().is_none() {
            return;
        }
        let keys = self.inventory_keys();
        if self.selected.as_ref().is_some_and(|k| keys.contains(k)) {
            return;
        }
        match keys.into_iter().next() {
            Some(first) => self.select_item(first),
            None => {
                self.selected = None;
                self.selected_part = None;
            }
        }
    }

    /// The first-open screen fills the centre and owns its two choices
    /// (sign in or open the sample), so the toolbar leaves them out.
    pub fn shows_first_run(&self) -> bool {
        matches!(self.inventory, Load::NotLoaded)
            && matches!(
                self.section,
                Section::Inventory | Section::Definition | Section::Lineage | Section::Access
            )
    }

    /// Items the Definition picker offers, by workspace: only types whose
    /// definition can be read. In the sample tenant, items it has no
    /// definition for follow the ones it does (`true` marks them).
    pub fn definition_picker_groups(&self) -> Vec<(&Workspace, Vec<(&Item, bool)>)> {
        let Some(inv) = self.inventory.ready() else {
            return Vec::new();
        };
        inv.workspaces
            .iter()
            .filter_map(|ws| {
                let mut items: Vec<(&Item, bool)> = inv
                    .items_in(&ws.id)
                    .filter(|i| {
                        sqlly_fabric::documented_support(
                            &i.item_type,
                            sqlly_fabric::Operation::ReadDefinition,
                        ) != sqlly_fabric::Support::NotSupported
                    })
                    .map(|i| (i, self.sample_definition_missing(i)))
                    .collect();
                items.sort_by_cached_key(|(i, missing)| (*missing, i.display_name.to_lowercase()));
                (!items.is_empty()).then_some((ws, items))
            })
            .collect()
    }

    /// Up/Down in Definition: through the definition's parts, or through
    /// the sample items offered when the sample has no definition here.
    pub fn move_definition(&mut self, delta: isize) -> bool {
        let Some(item) = self.selected_item() else {
            return false;
        };
        if self.sample_definition_missing(item) {
            let keys: Vec<ResourceKey> = self
                .items_with_definitions()
                .into_iter()
                .map(|i| i.key.clone())
                .collect();
            let current = self
                .sample_item_cursor
                .as_ref()
                .and_then(|k| keys.iter().position(|x| x == k));
            return match step_index(current, keys.len(), delta) {
                Some(ix) if Some(ix) != current => {
                    self.sample_item_cursor = Some(keys[ix].clone());
                    true
                }
                _ => false,
            };
        }
        let Some(Load::Ready(def)) = self.definitions.get(&item.key) else {
            return false;
        };
        let paths: Vec<String> = def.parts.iter().map(|p| p.path.clone()).collect();
        let current = self
            .current_part(def)
            .and_then(|p| paths.iter().position(|x| *x == p.path));
        match step_index(current, paths.len(), delta) {
            Some(ix) if Some(ix) != current => {
                self.selected_part = Some(paths[ix].clone());
                true
            }
            _ => false,
        }
    }

    /// Enter in Definition: opens the sample item under the cursor.
    pub fn activate_definition(&mut self) -> bool {
        let Some(item) = self.selected_item() else {
            return false;
        };
        if !self.sample_definition_missing(item) {
            return false;
        }
        let Some(key) = self.sample_item_cursor.take() else {
            return false;
        };
        self.select_item(key);
        true
    }

    /// Text of the Definition part shown now, for the copy shortcut.
    pub fn current_part_text(&self) -> Option<String> {
        let item = self.selected_item()?;
        let Some(Load::Ready(def)) = self.definitions.get(&item.key) else {
            return None;
        };
        self.current_part(def)?.text.clone()
    }

    /// Items of the Workspaces list in display order, workspace headings
    /// left out: the rows Up and Down step through.
    pub fn inventory_keys(&self) -> Vec<ResourceKey> {
        self.filtered_groups()
            .into_iter()
            .flat_map(|(_, items)| items.into_iter().map(|i| i.key.clone()))
            .collect()
    }

    /// Up/Down in Workspaces: selects the neighbouring item. Returns whether
    /// the selection changed.
    pub fn move_inventory(&mut self, delta: isize) -> bool {
        let keys = self.inventory_keys();
        let current = self
            .selected
            .as_ref()
            .and_then(|k| keys.iter().position(|x| x == k));
        match step_index(current, keys.len(), delta) {
            Some(ix) if Some(ix) != current => {
                self.select_item(keys[ix].clone());
                true
            }
            _ => false,
        }
    }

    /// Enter in Workspaces: with nothing selected, selects the first item so
    /// the inspector has something to show.
    pub fn activate_inventory(&mut self) -> bool {
        if self
            .selected
            .as_ref()
            .is_some_and(|k| self.inventory_keys().contains(k))
        {
            return false;
        }
        self.move_inventory(1)
    }

    /// Up/Down in Job runs: moves the cursor. An open detail follows it, so
    /// stepping through runs reads each one in turn.
    pub fn move_run(&mut self, delta: isize) -> bool {
        let ids: Vec<String> = self.visible_runs().iter().map(|r| r.id.clone()).collect();
        let current = self
            .run_cursor
            .as_ref()
            .or(self.selected_run.as_ref())
            .and_then(|id| ids.iter().position(|x| x == id));
        let Some(ix) = step_index(current, ids.len(), delta) else {
            return false;
        };
        let id = ids[ix].clone();
        if self.selected_run.is_some() {
            self.selected_run = Some(id.clone());
        }
        let changed = self.run_cursor.as_ref() != Some(&id);
        self.run_cursor = Some(id);
        changed
    }

    /// Enter in Job runs: opens the cursor run's detail, or closes it.
    pub fn toggle_run(&mut self) -> bool {
        let visible: Vec<String> = self.visible_runs().iter().map(|r| r.id.clone()).collect();
        let Some(id) = self
            .run_cursor
            .clone()
            .or_else(|| self.selected_run.clone())
            .filter(|id| visible.contains(id))
        else {
            return false;
        };
        self.selected_run = if self.selected_run.as_ref() == Some(&id) {
            None
        } else {
            Some(id.clone())
        };
        self.run_cursor = Some(id);
        true
    }

    /// Esc in Job runs: closes the open run's detail, leaving the cursor on
    /// it. Returns whether a detail was open.
    pub fn close_run(&mut self) -> bool {
        match self.selected_run.take() {
            Some(id) => {
                self.run_cursor = Some(id);
                true
            }
            None => false,
        }
    }

    /// A click on a run (row or timeline mark): opens its detail. Clicking
    /// the open run again leaves it open; Esc or its chevron closes it.
    pub fn open_run(&mut self, id: &str) {
        self.run_cursor = Some(id.to_string());
        self.selected_run = Some(id.to_string());
    }

    /// Opens Schema drift on drift target `ix`, with its lakehouse selected.
    pub fn open_drift_target(&mut self, ix: usize) -> bool {
        let Some(key) = self
            .drift
            .ready()
            .and_then(|t| t.get(ix))
            .map(|t| t.lakehouse.clone())
        else {
            return false;
        };
        self.select_item(key);
        self.selected_table = ix;
        self.section = Section::Drift;
        true
    }

    /// The drift table a run's failure message names, as an index into the
    /// drift targets: `Lakehouse.table` first, else the bare table name on a
    /// lakehouse in the run's workspace. Whole words, case-insensitive.
    pub fn drift_target_for_message(&self, message: &str, workspace_id: &str) -> Option<usize> {
        let targets = self.drift.ready()?;
        let text = message.to_lowercase();
        targets
            .iter()
            .position(|t| {
                self.item(&t.lakehouse).is_some_and(|lh| {
                    contains_word(
                        &text,
                        &format!("{}.{}", lh.display_name, t.report.table).to_lowercase(),
                    )
                })
            })
            .or_else(|| {
                targets.iter().position(|t| {
                    t.lakehouse.workspace_id == workspace_id
                        && contains_word(&text, &t.report.table.to_lowercase())
                })
            })
    }

    /// Up/Down in the snapshot comparison: moves the cursor over the listed
    /// changes.
    pub fn move_diff(&mut self, delta: isize) -> bool {
        let Some(d) = &self.diff else {
            return false;
        };
        let rows: Vec<usize> = diff_rows(d, self.change_filter)
            .into_iter()
            .map(|(ix, _)| ix)
            .collect();
        let current = self
            .diff_cursor
            .and_then(|c| rows.iter().position(|&x| x == c));
        match step_index(current, rows.len(), delta) {
            Some(pos) if Some(pos) != current => {
                self.diff_cursor = Some(rows[pos]);
                true
            }
            _ => false,
        }
    }

    /// Enter in the snapshot comparison: expands or folds the cursor row.
    pub fn toggle_diff(&mut self) -> bool {
        let Some(d) = &self.diff else {
            return false;
        };
        let Some(ix) = self.diff_cursor.filter(|c| {
            diff_rows(d, self.change_filter)
                .iter()
                .any(|(ix, _)| ix == c)
        }) else {
            return false;
        };
        if !self.expanded_diffs.remove(&ix) {
            self.expanded_diffs.insert(ix);
        }
        true
    }

    /// An inspector button opening another section for the selected item;
    /// remembers the item so that section can lead back to it.
    pub fn jump_from_inspector(&mut self, section: Section) {
        self.back_to = self.selected.clone();
        self.section = section;
    }

    /// Back to Workspaces with the item the inspector jumped from selected
    /// again. One step: the way back is used up.
    pub fn go_back(&mut self) -> bool {
        if self.section == Section::Inventory {
            return false;
        }
        // In Lineage, Back first walks the re-root trail.
        if self.section == Section::Lineage && self.lineage_back() {
            return true;
        }
        let Some(key) = self.back_to.take() else {
            return false;
        };
        self.section = Section::Inventory;
        self.select_item(key);
        true
    }

    /// The sample tenant has no definition for `item` although its type
    /// supports one: "View definition" would land on an empty state.
    pub fn sample_definition_missing(&self, item: &Item) -> bool {
        self.is_sample()
            && !self.definitions.contains_key(&item.key)
            && sqlly_fabric::documented_support(
                &item.item_type,
                sqlly_fabric::Operation::ReadDefinition,
            ) != sqlly_fabric::Support::NotSupported
    }

    /// Selected definition part, defaulting to the first decoded part.
    pub fn current_part<'a>(
        &self,
        def: &'a DecodedDefinition,
    ) -> Option<&'a sqlly_fabric::definition::DecodedPart> {
        match &self.selected_part {
            Some(path) => def
                .parts
                .iter()
                .find(|p| &p.path == path)
                .or(def.parts.first()),
            None => def.parts.first(),
        }
    }

    /// Items with a decoded definition loaded, by name: the items a
    /// "no definition here" state can point to instead.
    pub fn items_with_definitions(&self) -> Vec<&Item> {
        let Some(inv) = self.inventory.ready() else {
            return Vec::new();
        };
        let mut items: Vec<&Item> = inv
            .items
            .iter()
            .filter(|i| matches!(self.definitions.get(&i.key), Some(Load::Ready(_))))
            .collect();
        items.sort_by_cached_key(|i| i.display_name.to_lowercase());
        items
    }

    /// Runs in the scope and period that pass the status and item filters.
    pub fn visible_runs(&self) -> Vec<&JobInstance> {
        self.scoped_runs()
            .into_iter()
            .filter(|r| run_passes(r, self.run_filter, self.run_item.as_ref()))
            .collect()
    }

    /// Items that have runs in the loaded history, by name, for the item
    /// filter.
    pub fn run_items(&self) -> Vec<ResourceKey> {
        let runs = self.scoped_runs();
        let mut keys: Vec<ResourceKey> = runs
            .iter()
            .map(|r| r.item.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let name = |k: &ResourceKey| {
            self.run_item_name(k)
                .map(|n| n.to_lowercase())
                .unwrap_or_else(|| k.item_id.clone())
        };
        keys.sort_by_cached_key(|k| (name(k), k.clone()));
        keys
    }

    /// Workspaces the Job runs section is showing: those of the loaded runs,
    /// or before a load, the selected item's workspace (where Load fetches).
    pub fn runs_workspaces(&self) -> Vec<&Workspace> {
        let Some(inv) = self.inventory.ready() else {
            return Vec::new();
        };
        let scoped = self.scoped_runs();
        let ids: BTreeSet<&str> = match self.runs.ready() {
            Some(_) if !scoped.is_empty() => scoped
                .iter()
                .map(|r| r.item.workspace_id.as_str())
                .collect(),
            _ => self
                .selected
                .iter()
                .map(|k| k.workspace_id.as_str())
                .collect(),
        };
        inv.workspaces
            .iter()
            .filter(|w| ids.contains(w.id.as_str()))
            .collect()
    }

    /// Job runs gets an environment column when runs from more than one
    /// workspace are listed and at least one of them has an environment
    /// (Dev and Prod workspaces often share a name).
    pub fn runs_environment_column(&self) -> bool {
        let workspaces = self.runs_workspaces();
        workspaces.len() > 1 && workspaces.iter().any(|w| w.environment.is_some())
    }

    /// The environment of the workspace a run belongs to.
    pub fn run_environment(&self, run: &JobInstance) -> Option<Environment> {
        let ws = self.inventory.ready()?.workspace(&run.item.workspace_id)?;
        workspace_heading(ws).1
    }

    /// The workspace the Snapshots section compares: the chosen snapshots'
    /// workspace, else the selected item's (where Capture goes).
    pub fn snapshots_workspace(&self) -> Option<Workspace> {
        let inv = self.inventory.ready();
        if let Some(snap) = self
            .after
            .or(self.before)
            .and_then(|ix| self.snapshots.get(ix))
        {
            return Some(
                inv.and_then(|i| i.workspace(&snap.workspace_id))
                    .cloned()
                    .unwrap_or_else(|| Workspace {
                        id: snap.workspace_id.clone(),
                        display_name: snap.workspace_name.clone(),
                        description: None,
                        capacity_id: None,
                        environment: sqlly_fabric::environment_from_name(&snap.workspace_name),
                    }),
            );
        }
        let key = self.selected.as_ref()?;
        inv?.workspace(&key.workspace_id).cloned()
    }

    /// Where each dependency loop closes in a walk: `(row index, item it
    /// leads back to)`. Each loop is reported once, under the first row
    /// with an edge (in `direction`) back to an item already shown or to
    /// the selected item, both in the same loop. Edges that only join
    /// converging paths (no loop) never count.
    pub fn cycle_closures(
        &self,
        direction: Direction,
        rows: &[LineageRow],
    ) -> Vec<(usize, ResourceKey)> {
        let Some(start) = &self.selected else {
            return Vec::new();
        };
        let components = self.lineage.cycles();
        let component_of = |key: &ResourceKey| components.iter().position(|c| c.contains(key));
        let mut shown: Vec<&ResourceKey> = vec![start];
        let mut closed: BTreeSet<usize> = BTreeSet::new();
        let mut out = Vec::new();
        for (ix, row) in rows.iter().enumerate() {
            shown.push(&row.key);
            let Some(comp) = component_of(&row.key) else {
                continue;
            };
            if closed.contains(&comp) {
                continue;
            }
            let back = self.lineage.edges.iter().find_map(|e| {
                let (near, far) = match direction {
                    Direction::Downstream => (&e.from, &e.to),
                    Direction::Upstream => (&e.to, &e.from),
                };
                (near == &row.key && shown.contains(&far) && component_of(far) == Some(comp))
                    .then(|| far.clone())
            });
            if let Some(target) = back {
                closed.insert(comp);
                out.push((ix, target));
            }
        }
        out
    }

    pub fn lineage_rows(&self) -> Vec<LineageRow> {
        self.lineage_rows_for(self.lineage_direction)
    }

    pub fn lineage_rows_for(&self, direction: Direction) -> Vec<LineageRow> {
        match &self.selected {
            Some(key) => self.lineage.walk(key, direction, LINEAGE_DEPTH),
            None => Vec::new(),
        }
    }

    /// Items Lineage was rooted on before the re-roots that led to the
    /// selected item, oldest first. Empty once the selection changed some
    /// other way (the trail no longer leads here).
    pub fn lineage_trail(&self) -> &[ResourceKey] {
        if self.lineage_trail_at.is_some() && self.lineage_trail_at == self.selected {
            &self.lineage_trail
        } else {
            &[]
        }
    }

    /// Re-roots Lineage on `key` (a row click or Enter), remembering the
    /// current root so Back can return to it.
    pub fn reroot_lineage(&mut self, key: ResourceKey) -> bool {
        if self.selected.as_ref() == Some(&key) {
            return false;
        }
        if self.lineage_trail().is_empty() {
            self.lineage_trail.clear();
        }
        if let Some(current) = self.selected.clone() {
            self.lineage_trail.push(current);
        }
        self.select_item(key.clone());
        self.lineage_trail_at = Some(key);
        self.lineage_cursor = None;
        true
    }

    /// Back in Lineage (Alt+Left or the Back button): re-roots on the item
    /// before the current one in the trail, with the cursor on the item it
    /// came back from.
    pub fn lineage_back(&mut self) -> bool {
        if self.lineage_trail().is_empty() {
            return false;
        }
        let Some(previous) = self.lineage_trail.pop() else {
            return false;
        };
        let from = self.selected.clone();
        self.select_item(previous.clone());
        self.lineage_trail_at = (!self.lineage_trail.is_empty()).then_some(previous);
        self.lineage_cursor = from;
        true
    }

    /// A breadcrumb click: back to trail entry `ix`.
    pub fn lineage_back_to(&mut self, ix: usize) -> bool {
        if ix >= self.lineage_trail().len() {
            return false;
        }
        self.lineage_trail.truncate(ix + 1);
        self.lineage_back()
    }

    /// Up/Down in Lineage: moves the cursor over the rows of the current
    /// direction.
    pub fn move_lineage(&mut self, delta: isize) -> bool {
        let rows = self.lineage_rows();
        let current = self
            .lineage_cursor
            .as_ref()
            .and_then(|k| rows.iter().position(|r| &r.key == k));
        match step_index(current, rows.len(), delta) {
            Some(ix) if Some(ix) != current => {
                self.lineage_cursor = Some(rows[ix].key.clone());
                true
            }
            _ => false,
        }
    }

    /// Enter in Lineage: re-roots on the cursor row, or puts the cursor on
    /// the first row when there is none.
    pub fn activate_lineage(&mut self) -> bool {
        let rows = self.lineage_rows();
        match self
            .lineage_cursor
            .clone()
            .filter(|k| rows.iter().any(|r| &r.key == k))
        {
            Some(key) => self.reroot_lineage(key),
            None => self.move_lineage(1),
        }
    }

    /// Left/Right in Lineage: Upstream or Downstream (the left and right
    /// columns of the side-by-side layout).
    pub fn set_lineage_direction(&mut self, direction: Direction) -> bool {
        if self.lineage_direction == direction {
            return false;
        }
        self.lineage_direction = direction;
        self.lineage_cursor = None;
        true
    }

    /// Items in `workspace_id` whose evidence Lineage has not inspected,
    /// with the reason, by name: what an empty or partial lineage is
    /// missing.
    pub fn lineage_gaps(&self, workspace_id: &str) -> Vec<(ResourceKey, LineageGap)> {
        let Some(inv) = self.inventory.ready() else {
            return Vec::new();
        };
        let mut gaps: Vec<(&Item, LineageGap)> = inv
            .items_in(workspace_id)
            .filter(|i| !self.lineage.inspected.contains(&i.key))
            .map(|i| {
                let gap = match self.definitions.get(&i.key) {
                    Some(Load::Loading) => LineageGap::Loading,
                    Some(Load::Failed(Failure::Api(ApiError::Forbidden { .. }))) => {
                        LineageGap::NoPermission
                    }
                    Some(Load::Failed(Failure::NotSupported)) => LineageGap::NotSupported,
                    Some(Load::Failed(_)) => LineageGap::Failed,
                    _ if sqlly_fabric::documented_support(
                        &i.item_type,
                        sqlly_fabric::Operation::ReadDefinition,
                    ) == sqlly_fabric::Support::NotSupported =>
                    {
                        LineageGap::NotSupported
                    }
                    _ if self.is_sample() => LineageGap::NoSampleDefinition,
                    _ => LineageGap::NotLoaded,
                };
                (i, gap)
            })
            .collect();
        gaps.sort_by_cached_key(|(i, _)| (i.display_name.to_lowercase(), i.key.clone()));
        gaps.into_iter().map(|(i, g)| (i.key.clone(), g)).collect()
    }

    /// Items whose definitions "Load remaining definitions" would fetch.
    pub fn lineage_loadable(&self, workspace_id: &str) -> Vec<ResourceKey> {
        self.lineage_gaps(workspace_id)
            .into_iter()
            .filter(|(_, g)| *g == LineageGap::NotLoaded)
            .map(|(k, _)| k)
            .collect()
    }

    /// Picks snapshot `ix` as "before"; if it was "after", the old "before"
    /// takes its place so the pair stays distinct.
    pub fn set_before(&mut self, ix: usize) {
        if self.after == Some(ix) {
            self.after = self.before;
        }
        self.before = Some(ix);
        self.dismiss_capture_failure();
        self.recompute_diff();
    }

    /// A failed capture stops being reported: its notice was dismissed, or
    /// the user moved on to another pair.
    pub fn dismiss_capture_failure(&mut self) {
        if matches!(self.capture, Load::Failed(_)) {
            self.capture = Load::NotLoaded;
        }
    }

    /// Picks snapshot `ix` as "after", swapping like [`Self::set_before`].
    pub fn set_after(&mut self, ix: usize) {
        if self.before == Some(ix) {
            self.before = self.after;
        }
        self.after = Some(ix);
        self.dismiss_capture_failure();
        self.recompute_diff();
    }

    /// Clicking a change count: filters to it, or clears when it is the
    /// active filter already.
    pub fn toggle_change_filter(&mut self, change: ItemChange) {
        let filter = if self.change_filter == Some(change) {
            None
        } else {
            Some(change)
        };
        self.set_change_filter(filter);
    }

    /// Narrows the comparison to `filter` (`None` lists every change). Rows
    /// still listed keep their expansion and the keyboard cursor; rows the
    /// filter hides lose them.
    pub fn set_change_filter(&mut self, filter: Option<ItemChange>) {
        self.change_filter = filter;
        let Some(d) = &self.diff else {
            return;
        };
        let visible: BTreeSet<usize> = diff_rows(d, filter).into_iter().map(|(ix, _)| ix).collect();
        self.expanded_diffs.retain(|ix| visible.contains(ix));
        self.expanded_folds
            .retain(|(ix, _, _)| visible.contains(ix));
        if self.diff_cursor.is_some_and(|c| !visible.contains(&c)) {
            self.diff_cursor = None;
        }
    }

    /// Left/Right over the change chips: steps through All, then each kind
    /// that has items (in chip order), stopping at the ends.
    pub fn step_change_filter(&mut self, delta: isize) -> bool {
        let Some(d) = &self.diff else {
            return false;
        };
        let stops: Vec<Option<ItemChange>> = std::iter::once(None)
            .chain(
                CHIP_ORDER
                    .into_iter()
                    .filter(|&c| d.count(c) > 0 || self.change_filter == Some(c))
                    .map(Some),
            )
            .collect();
        let current = stops.iter().position(|f| *f == self.change_filter);
        match step_index(current, stops.len(), delta) {
            Some(pos) if Some(pos) != current => {
                self.set_change_filter(stops[pos]);
                true
            }
            _ => false,
        }
    }

    /// Opens or folds a run of unchanged lines in an expanded diff.
    pub fn toggle_fold(&mut self, item: usize, part: usize, start: usize) {
        if !self.expanded_folds.remove(&(item, part, start)) {
            self.expanded_folds.insert((item, part, start));
        }
    }

    /// Swaps the Before and After snapshots.
    pub fn swap_pair(&mut self) {
        std::mem::swap(&mut self.before, &mut self.after);
        self.dismiss_capture_failure();
        self.recompute_diff();
    }

    /// Whether the Before snapshot was captured after the After one, so
    /// Added and Removed read backwards.
    pub fn before_is_newer(&self) -> bool {
        match (self.before, self.after) {
            (Some(b), Some(a)) => match (self.snapshots.get(b), self.snapshots.get(a)) {
                (Some(b), Some(a)) => b.captured_at > a.captured_at,
                _ => false,
            },
            _ => false,
        }
    }

    /// The chosen pair, when it is two different snapshots.
    fn diff_pair(&self) -> Option<(&Arc<Snapshot>, &Arc<Snapshot>)> {
        match (self.before, self.after) {
            (Some(b), Some(a)) if b != a => self.snapshots.get(b).zip(self.snapshots.get(a)),
            _ => None,
        }
    }

    fn diff_job_for_pair(&self) -> Option<DiffJob> {
        let (before, after) = self.diff_pair()?;
        Some(DiffJob {
            rev: self.diff_rev,
            before: before.clone(),
            after: after.clone(),
            // Workspaces in one deployment pipeline pair by the pipeline.
            pairs: self
                .envs
                .workspace_pairs(&before.workspace_id, &after.workspace_id),
        })
    }

    /// Recomputes the snapshot diff for the chosen pair: at once, or with
    /// `defer_diff` by leaving it pending for [`Self::diff_job`].
    pub fn recompute_diff(&mut self) {
        self.expanded_diffs.clear();
        self.expanded_folds.clear();
        self.diff_cursor = None;
        self.change_filter = None;
        self.diff_rev += 1;
        self.diff = None;
        self.diff_pending = false;
        if let Some(job) = self.diff_job_for_pair() {
            if self.defer_diff {
                self.diff_pending = true;
            } else {
                self.diff = Some(job.run());
            }
        }
        self.refresh_env_findings();
    }

    /// The comparison waiting to be computed, if any.
    pub fn diff_job(&self) -> Option<DiffJob> {
        self.diff_pending
            .then(|| self.diff_job_for_pair())
            .flatten()
    }

    /// Delivers a comparison computed from [`Self::diff_job`]. Dropped
    /// (returns false) when the pair changed meanwhile.
    pub fn apply_diff(&mut self, rev: u64, diff: SnapshotDiff) -> bool {
        if !self.diff_pending || rev != self.diff_rev {
            return false;
        }
        self.diff = Some(diff);
        self.diff_pending = false;
        self.refresh_env_findings();
        true
    }

    /// Adds a snapshot and selects it as "after", with the previous newest as
    /// "before" when there is one.
    pub fn push_snapshot(&mut self, snapshot: Snapshot) {
        self.snapshots.push(Arc::new(snapshot));
        self.snap_rev += 1;
        let newest = self.snapshots.len() - 1;
        self.before = newest.checked_sub(1).or(self.before);
        self.after = Some(newest);
        self.recompute_diff();
    }

    /// Removes the snapshot at `index`, re-pointing `before` / `after` cleanly
    /// and recomputing the diff.
    pub fn remove_snapshot(&mut self, index: usize) -> bool {
        if index >= self.snapshots.len() {
            return false;
        }
        self.snapshots.remove(index);
        self.snap_rev += 1;
        if self.snapshots.is_empty() {
            self.before = None;
            self.after = None;
        } else {
            let newest = self.snapshots.len() - 1;
            self.after = Some(newest);
            self.before = newest.checked_sub(1);
        }
        self.recompute_diff();
        true
    }

    /// Adds several snapshots at once (the ones kept on disk), choosing
    /// the newest two and comparing once rather than once per snapshot.
    pub fn extend_snapshots(&mut self, snapshots: Vec<Snapshot>) {
        if snapshots.is_empty() {
            return;
        }
        self.snapshots.extend(snapshots.into_iter().map(Arc::new));
        self.snap_rev += 1;
        let newest = self.snapshots.len() - 1;
        self.before = newest.checked_sub(1).or(self.before);
        self.after = Some(newest);
        self.recompute_diff();
    }

    /// Fills every section from the synthetic sample tenant.
    pub fn load_sample(&mut self, now: DateTime<Utc>) {
        let section = self.section;
        let stash = if matches!(self.mode, Mode::Live { .. }) && self.inventory.ready().is_some() {
            let mut live = std::mem::take(self);
            live.settle_loading();
            Some(Box::new(live))
        } else {
            self.before_sample.take()
        };
        self.section = section;
        self.reset_for(Mode::Sample);
        self.before_sample = stash;
        let tenant = sqlly_fabric::sample::sample_tenant(now);
        let inventory = tenant.inventory;

        for (key, raw) in &tenant.definitions {
            self.set_definition(
                key.clone(),
                Load::Ready(Arc::new(decode_definition(raw, MAX_PART_BYTES))),
            );
        }
        for key in &tenant.denied_definitions {
            self.set_definition(
                key.clone(),
                Load::Failed(Failure::Api(ApiError::Forbidden {
                    message:
                        "The identity does not have permission to read this item's definition."
                            .into(),
                    request_id: Some("sample-request-0403".into()),
                })),
            );
        }

        let targets = tenant
            .tables
            .iter()
            .map(|t| DriftTarget {
                lakehouse: t.lakehouse.clone(),
                report: sqlly_fabric::drift::compare(t.delta.as_ref(), t.sql.as_ref()),
            })
            .collect();
        self.set_drift_targets(targets);

        // Snapshot pair for the Dev workspace: yesterday vs now.
        if let Some(dev) = tenant
            .yesterday_items
            .first()
            .map(|i| i.key.workspace_id.clone())
            && let Some(ws) = inventory.workspace(&dev).cloned()
        {
            let decode_map = |defs: &[(ResourceKey, sqlly_fabric::definition::RawDefinition)]| {
                defs.iter()
                    .map(|(k, raw)| (k.clone(), decode_definition(raw, MAX_PART_BYTES)))
                    .collect::<BTreeMap<_, _>>()
            };
            let yesterday_defs = decode_map(&tenant.yesterday_definitions);
            let yesterday =
                snapshot_items(&tenant.yesterday_items, &yesterday_defs, &BTreeSet::new());
            let now_items: Vec<Item> = inventory.items_in(&dev).cloned().collect();
            let now_defs = decode_map(&tenant.definitions);
            let denied: BTreeSet<ResourceKey> = tenant.denied_definitions.iter().cloned().collect();
            let current = snapshot_items(&now_items, &now_defs, &denied);
            self.push_snapshot(build_snapshot(
                SAMPLE_BEFORE_LABEL,
                now - chrono::Duration::hours(24),
                ws.id.clone(),
                ws.display_name.clone(),
                yesterday,
                true,
                Vec::new(),
                FactSource::SampleData,
            ));
            self.push_snapshot(build_snapshot(
                SAMPLE_AFTER_LABEL,
                now,
                ws.id.clone(),
                ws.display_name.clone(),
                current,
                true,
                Vec::new(),
                FactSource::SampleData,
            ));
        }

        self.load_sample_runs(now);

        self.lineage = build_lineage(&inventory, &self.definitions, tenant.declared_edges, now);
        self.access.load_sample(now);

        // Open on the sample's showcase item, the first one it ships a
        // definition for: View definition, Job runs and Lineage all lead
        // somewhere from it.
        self.selected = tenant
            .definitions
            .first()
            .map(|(k, _)| k.clone())
            .filter(|k| inventory.item(k).is_some())
            .or_else(|| inventory.items.first().map(|i| i.key.clone()));
        self.set_inventory(Load::Ready(inventory));
        self.load_sample_envs(&tenant.deployment);
    }
}

/// Moves a list cursor `delta` rows within `len` rows, stopping at the
/// ends. Without a cursor (or with one past the end) Down lands on the first
/// row and Up on the last. `None` only for an empty list.
pub fn step_index(current: Option<usize>, len: usize, delta: isize) -> Option<usize> {
    let last = len.checked_sub(1)?;
    Some(match current.filter(|&c| c <= last) {
        None if delta < 0 => last,
        None => 0,
        Some(c) => c.saturating_add_signed(delta).min(last),
    })
}

/// Items of a snapshot comparison to list, with their index in
/// `diff.items`: every changed item when `filter` is `None`, otherwise only
/// items with that change (Unchanged included when asked for).
pub fn diff_rows(diff: &SnapshotDiff, filter: Option<ItemChange>) -> Vec<(usize, &ItemDiff)> {
    diff.items
        .iter()
        .enumerate()
        .filter(|(_, i)| match filter {
            Some(change) => i.change == change,
            None => i.change != ItemChange::Unchanged,
        })
        .collect()
}

/// What the Job runs "Failure reason" column shows for a run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RunReason {
    /// A failed run's message (or its error code when no message came).
    Failure(String),
    /// Nothing: the run has not failed. A queued or running run's ID is in
    /// its details, not in a column about failures.
    None,
}

/// Fabric shortens long job failure messages without marking the cut. A long
/// message that stops on a letter or digit was most likely cut there.
pub fn looks_cut_short(message: &str) -> bool {
    const LONG: usize = 200;
    let m = message.trim_end();
    m.chars().count() >= LONG && m.chars().last().is_some_and(char::is_alphanumeric)
}

pub fn run_reason(run: &JobInstance) -> RunReason {
    match run.status {
        JobStatus::Failed => match run
            .failure_message
            .as_ref()
            .or(run.failure_code.as_ref())
            .filter(|m| !m.trim().is_empty())
        {
            Some(m) => RunReason::Failure(m.clone()),
            None => RunReason::None,
        },
        JobStatus::InProgress
        | JobStatus::NotStarted
        | JobStatus::Unknown(_)
        | JobStatus::Completed
        | JobStatus::Cancelled
        | JobStatus::Deduped => RunReason::None,
    }
}

/// Translation key for the plain sentence explaining why a workspace could
/// not be listed.
pub fn listing_failure_key(kind: ListingFailure) -> &'static str {
    match kind {
        ListingFailure::NoAccess => "fabric_studio.inventory.failed_no_access",
        ListingFailure::SignInExpired => "fabric_studio.inventory.failed_sign_in",
        ListingFailure::NotFound => "fabric_studio.inventory.failed_not_found",
        ListingFailure::Throttled => "fabric_studio.inventory.failed_throttled",
        ListingFailure::Other => "fabric_studio.inventory.failed_other",
    }
}

/// Why Lineage has no evidence from an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineageGap {
    /// Its definition can be read but has not been loaded.
    NotLoaded,
    Loading,
    /// The sample tenant ships no definition for it.
    NoSampleDefinition,
    /// Reading its definition was refused.
    NoPermission,
    /// Fabric does not export definitions for its type.
    NotSupported,
    /// Reading its definition failed another way.
    Failed,
}

/// `needle` appears in `haystack` as a whole word (not inside a longer
/// name); both already lowercased.
fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    haystack.match_indices(needle).any(|(at, _)| {
        !word(haystack[..at].chars().next_back())
            && !word(haystack[at + needle.len()..].chars().next())
    })
}

/// The workspaces a section header names, grouped by name in first-seen
/// order with their environments, so Dev and Prod copies of one workspace
/// read "Larkspur Sales Dev Prod" rather than the name twice. Workspaces
/// without an environment are never merged with ones that have one.
pub fn scope_groups(workspaces: &[&Workspace]) -> Vec<(String, Vec<Environment>)> {
    let mut out: Vec<(String, Vec<Environment>)> = Vec::new();
    for ws in workspaces {
        let (name, env) = workspace_heading(ws);
        let group = out
            .iter_mut()
            .find(|(n, envs)| *n == name && env.is_some() && !envs.is_empty());
        match (group, env) {
            (Some((_, envs)), Some(env)) => {
                if !envs.contains(&env) {
                    envs.push(env);
                }
            }
            _ => out.push((name, env.into_iter().collect())),
        }
    }
    out
}

/// Whether a run passes the status filter and, when set, belongs to `item`.
pub fn run_passes(run: &JobInstance, status: RunFilter, item: Option<&ResourceKey>) -> bool {
    let status_ok = match status {
        RunFilter::All => true,
        RunFilter::Failed => run.status == JobStatus::Failed,
        // Anything without a known outcome yet: running, queued, and a
        // status SQLLY does not recognise (it may still be going).
        RunFilter::Active => matches!(
            run.status,
            JobStatus::InProgress | JobStatus::NotStarted | JobStatus::Unknown(_)
        ),
    };
    status_ok && item.is_none_or(|k| &run.item == k)
}

/// Translation key for an item type's Fabric display name, looked up by its
/// REST name so known types SQLLY keeps as `Other` (Reflex, Dashboard, …)
/// still read naturally. `None`: show the REST name as-is.
pub fn item_type_key(item_type: &ItemType) -> Option<&'static str> {
    Some(match item_type.api_name() {
        "Lakehouse" => "fabric_studio.item_types.lakehouse",
        "Warehouse" => "fabric_studio.item_types.warehouse",
        "SQLEndpoint" => "fabric_studio.item_types.sql_endpoint",
        "SQLDatabase" => "fabric_studio.item_types.sql_database",
        "MirroredDatabase" => "fabric_studio.item_types.mirrored_database",
        "Eventhouse" => "fabric_studio.item_types.eventhouse",
        "KQLDatabase" => "fabric_studio.item_types.kql_database",
        "KQLQueryset" => "fabric_studio.item_types.kql_queryset",
        "KQLDashboard" => "fabric_studio.item_types.kql_dashboard",
        "Eventstream" => "fabric_studio.item_types.eventstream",
        "DataPipeline" => "fabric_studio.item_types.data_pipeline",
        "CopyJob" => "fabric_studio.item_types.copy_job",
        "Dataflow" => "fabric_studio.item_types.dataflow",
        "Notebook" => "fabric_studio.item_types.notebook",
        "SparkJobDefinition" => "fabric_studio.item_types.spark_job_definition",
        "Environment" => "fabric_studio.item_types.environment",
        "SemanticModel" => "fabric_studio.item_types.semantic_model",
        "Report" => "fabric_studio.item_types.report",
        "GraphQLApi" => "fabric_studio.item_types.graphql_api",
        "Reflex" => "fabric_studio.item_types.reflex",
        "Dashboard" => "fabric_studio.item_types.dashboard",
        "PaginatedReport" => "fabric_studio.item_types.paginated_report",
        "Datamart" => "fabric_studio.item_types.datamart",
        "MLModel" => "fabric_studio.item_types.ml_model",
        "MLExperiment" => "fabric_studio.item_types.ml_experiment",
        _ => return None,
    })
}

/// Translation key for a job type's display name; `None` shows it raw.
pub fn job_type_key(job_type: &str) -> Option<&'static str> {
    Some(match job_type.to_ascii_lowercase().as_str() {
        "runnotebook" => "fabric_studio.job_types.run_notebook",
        "pipelinerunnotebook" => "fabric_studio.job_types.pipeline_run_notebook",
        "pipeline" => "fabric_studio.job_types.pipeline",
        "tablemaintenance" => "fabric_studio.job_types.table_maintenance",
        "defaultjob" => "fabric_studio.job_types.default_job",
        "sparkjob" => "fabric_studio.job_types.spark_job",
        _ => return None,
    })
}

/// A workspace name with the environment token SQLLY read from it taken
/// out, so a heading can show the environment once as its own label
/// ("Sales [Prod]" -> "Sales" + Prod). User-set labels and names that would
/// be left empty keep the full name.
pub fn workspace_heading(ws: &Workspace) -> (String, Option<Environment>) {
    let Some(label) = ws.environment else {
        return (ws.display_name.clone(), None);
    };
    let name = match label.source {
        LabelSource::WorkspaceName => strip_environment_token(&ws.display_name),
        // The name's own token is dropped only when it agrees with the stage.
        LabelSource::DeploymentStage => sqlly_fabric::environment_from_name(&ws.display_name)
            .filter(|l| l.environment == label.environment)
            .and_then(|_| strip_environment_token(&ws.display_name)),
        LabelSource::User => None,
    };
    (
        name.unwrap_or_else(|| ws.display_name.clone()),
        Some(label.environment),
    )
}

/// `name` without its first environment token and the brackets or
/// separators around it; `None` when nothing would be left.
fn strip_environment_token(name: &str) -> Option<String> {
    const SEPARATORS: &[char] = &[' ', '-', '_', '.', '|', ':', '/', '\u{00b7}'];
    let mut start = None;
    let mut token_start = 0;
    for (ix, c) in name.char_indices().chain([(name.len(), ' ')]) {
        if c.is_ascii_alphanumeric() {
            continue;
        }
        let token = &name[token_start..ix];
        if !token.is_empty() && sqlly_fabric::environment_from_name(token).is_some() {
            start = Some((token_start, ix));
            break;
        }
        token_start = ix + c.len_utf8();
    }
    let (mut a, mut b) = start?;
    let bytes = name.as_bytes();
    if a > 0 && b < name.len() {
        let pair = (bytes[a - 1], bytes[b]);
        if matches!(pair, (b'[', b']') | (b'(', b')')) {
            a -= 1;
            b += 1;
        }
    }
    let joined = format!("{} {}", &name[..a], &name[b..]);
    let words: Vec<&str> = joined.split_whitespace().collect();
    let out = words
        .join(" ")
        .trim_matches(|c: char| SEPARATORS.contains(&c))
        .trim()
        .to_string();
    (!out.is_empty()).then_some(out)
}

/// `text` shortened in the middle when it is longer than `head + tail`
/// characters, so an ID keeps both ends ("3f2a9c1e…7b40"). The full value
/// stays available through its copy button.
pub fn middle_ellipsis(text: &str, head: usize, tail: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= head + tail + 1 {
        return text.to_string();
    }
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{start}\u{2026}{end}")
}

fn item_matches(item: &Item, needle: &str) -> bool {
    item.display_name.to_lowercase().contains(needle)
        || item.key.item_id.to_lowercase().contains(needle)
        || item.item_type.api_name().to_lowercase().contains(needle)
        || item
            .description
            .as_deref()
            .is_some_and(|d| d.to_lowercase().contains(needle))
}

/// Snapshot items for `items`, using decoded definitions where present.
pub fn snapshot_items(
    items: &[Item],
    definitions: &BTreeMap<ResourceKey, DecodedDefinition>,
    denied: &BTreeSet<ResourceKey>,
) -> Vec<sqlly_fabric::snapshot::SnapshotItem> {
    items
        .iter()
        .map(|item| {
            if denied.contains(&item.key) {
                return snapshot_item(item, DefinitionStatus::Denied("403".into()), None);
            }
            match definitions.get(&item.key) {
                Some(def) => snapshot_item(item, DefinitionStatus::Captured, Some(def)),
                None if sqlly_fabric::documented_support(
                    &item.item_type,
                    sqlly_fabric::Operation::ReadDefinition,
                ) == sqlly_fabric::Support::Supported =>
                {
                    snapshot_item(item, DefinitionStatus::NotRequested, None)
                }
                None => snapshot_item(item, DefinitionStatus::NotSupported, None),
            }
        })
        .collect()
}

/// Lineage from declared edges plus ids found in loaded definitions.
pub fn build_lineage(
    inventory: &Inventory,
    definitions: &BTreeMap<ResourceKey, Load<Arc<DecodedDefinition>>>,
    declared: Vec<DependencyEdge>,
    now: DateTime<Utc>,
) -> LineageGraph {
    build_lineage_from(
        &inventory.items,
        &loaded_definitions(definitions),
        declared,
        now,
    )
}

/// The definitions that finished loading, shared rather than copied, so a
/// lineage build can take them to another thread.
pub fn loaded_definitions(
    definitions: &BTreeMap<ResourceKey, Load<Arc<DecodedDefinition>>>,
) -> Vec<(ResourceKey, Arc<DecodedDefinition>)> {
    definitions
        .iter()
        .filter_map(|(k, d)| d.ready().map(|d| (k.clone(), d.clone())))
        .collect()
}

/// [`build_lineage`] from its parts, which a background thread can own.
pub fn build_lineage_from(
    items: &[Item],
    definitions: &[(ResourceKey, Arc<DecodedDefinition>)],
    declared: Vec<DependencyEdge>,
    now: DateTime<Utc>,
) -> LineageGraph {
    let mut graph = LineageGraph::new();
    for edge in &declared {
        graph.mark_inspected(edge.to.clone());
    }
    graph.add_edges(declared);
    let loaded: Vec<(ResourceKey, &DecodedDefinition)> = definitions
        .iter()
        .map(|(k, d)| (k.clone(), d.as_ref()))
        .collect();
    graph.declare_from_definitions(items, &loaded, now);
    graph.infer_from_definitions(items, &loaded, now);
    graph
}

/// Short, stable icon choice for an item type.
pub fn item_icon(item_type: &ItemType) -> crate::icon_catalog::AppIcon {
    use crate::icon_catalog::AppIcon;
    match item_type {
        ItemType::Lakehouse => AppIcon::Database,
        ItemType::Warehouse | ItemType::SqlDatabase => AppIcon::Server,
        ItemType::SqlEndpoint | ItemType::MirroredDatabase => AppIcon::Table,
        // Real-time stores get their own glyph so they never read as a
        // lakehouse.
        ItemType::Eventhouse | ItemType::KqlDatabase => AppIcon::Trigger,
        ItemType::KqlQueryset => AppIcon::Search,
        ItemType::Eventstream => AppIcon::Event,
        ItemType::DataPipeline | ItemType::CopyJob | ItemType::Dataflow => AppIcon::Sequence,
        ItemType::Notebook | ItemType::SparkJobDefinition | ItemType::Environment => {
            AppIcon::Terminal
        }
        // Not PlanMap: that is the Lineage rail glyph.
        ItemType::SemanticModel => AppIcon::MaterializedView,
        ItemType::Report | ItemType::KqlDashboard => AppIcon::Statistics,
        ItemType::GraphQlApi => AppIcon::Globe,
        ItemType::Other(_) => AppIcon::Extension,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_items_shared_with_the_lineage_build_are_copied_once_per_inventory() {
        let mut st = StudioState::new();
        assert!(st.share_items().is_none(), "nothing loaded");
        st.load_sample(now());
        let first = st.share_items().expect("items");
        let again = st.share_items().expect("items");
        assert!(
            Arc::ptr_eq(&first, &again),
            "the same allocation, not a copy"
        );
        assert_eq!(*first, st.inventory.ready().unwrap().items);

        // A load that copied the items off the UI thread hands them in.
        let inv = st.inventory.ready().cloned().unwrap();
        let prepared = Arc::new(inv.items.clone());
        st.set_inventory_shared(inv, prepared.clone());
        assert!(Arc::ptr_eq(&st.share_items().unwrap(), &prepared));

        // A new inventory never reuses the old items.
        let mut smaller = st.inventory.ready().cloned().unwrap();
        smaller.items.truncate(1);
        st.set_inventory(Load::Ready(smaller));
        assert_eq!(st.share_items().unwrap().len(), 1);
    }

    #[test]
    fn failures_pick_glyph_severity_and_action() {
        let throttled = Failure::Api(ApiError::Throttled {
            retry_after_secs: Some(30),
            message: String::new(),
        });
        assert_eq!(throttled.severity(), Severity::Warning);
        assert_eq!(throttled.action(), FailureAction::Retry);
        assert_eq!(
            Failure::SignInRequired.action(),
            FailureAction::ManageAccounts
        );
        assert_eq!(
            Failure::AccountNotRegistered.action(),
            FailureAction::ManageAccounts
        );
        for f in [Failure::NotSupported, Failure::NotAvailableLive] {
            assert_eq!(f.severity(), Severity::Info);
            assert_eq!(f.action(), FailureAction::None);
        }
        let net = Failure::Api(ApiError::Transport("reset".into()));
        assert_eq!(net.severity(), Severity::Error);
        assert_eq!(net.action(), FailureAction::Retry);
    }

    fn now() -> DateTime<Utc> {
        DateTime::parse_from_rfc3339("2026-12-07T14:00:00Z")
            .unwrap()
            .with_timezone(&Utc)
    }

    #[test]
    fn sections_cycle_both_ways() {
        let mut s = Section::Inventory;
        for _ in 0..Section::ALL.len() {
            s = s.next();
        }
        assert_eq!(s, Section::Inventory);
        assert_eq!(Section::Inventory.prev(), Section::DevOps);
        assert_eq!(Section::Inventory.next(), Section::Discover);
    }

    #[test]
    fn the_rail_lists_every_section_once_with_rising_shortcuts() {
        let rail: Vec<Section> = Section::GROUPS
            .iter()
            .flat_map(|g| g.sections.iter().copied())
            .collect();
        assert_eq!(rail.len(), Section::ALL.len());
        for section in Section::ALL {
            assert_eq!(rail.iter().filter(|s| **s == section).count(), 1);
        }
        let digits: Vec<usize> = rail.iter().filter_map(|s| s.digit()).collect();
        assert_eq!(digits, (1..=9).collect::<Vec<_>>());
        assert_eq!(Section::for_digit(9), Some(Section::Environments));
        assert_eq!(Section::for_digit(0), None);
        assert_eq!(Section::for_digit(10), None);
        assert_eq!(Section::Inventory.rail_row(), 1);
        // Two headings and the three sections of the first group before it.
        assert_eq!(Section::Drift.rail_row(), 5);
    }

    #[test]
    fn sample_fills_every_section_and_is_labeled() {
        let mut st = StudioState::new();
        st.load_sample(now());
        assert!(st.is_sample());
        let inv = st.inventory.ready().expect("inventory");
        assert_eq!(inv.source, FactSource::SampleData);
        assert!(!inv.complete, "sample exercises the partial-listing state");
        assert!(st.selected.is_some());
        assert!(st.drift.ready().is_some_and(|t| !t.is_empty()));
        assert_eq!(st.snapshots.len(), 3, "yesterday, now, and Prod now");
        assert!(st.diff.is_some());
        assert!(st.runs.ready().is_some_and(|r| !r.is_empty()));
        assert!(!st.lineage.edges.is_empty());
        assert!(
            st.definitions
                .values()
                .any(|d| matches!(d, Load::Failed(Failure::Api(ApiError::Forbidden { .. }))))
        );
    }

    #[test]
    fn sample_lists_items_that_have_definitions() {
        let mut st = StudioState::new();
        assert!(st.items_with_definitions().is_empty());
        st.load_sample(now());
        let items = st.items_with_definitions();
        assert!(!items.is_empty());
        assert!(
            items
                .iter()
                .all(|i| matches!(st.definitions.get(&i.key), Some(Load::Ready(_))))
        );
        let names: Vec<String> = items
            .iter()
            .map(|i| i.display_name.to_lowercase())
            .collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
    }

    #[test]
    fn drift_chooser_switches_to_a_select_when_tables_do_not_fit() {
        let w = DriftHeaderWidths {
            available: 900.0,
            title: 110.0,
            segmented: 400.0,
            select: 320.0,
            sql_button: 140.0,
            gap: 8.0,
        };
        // Everything on one row.
        let l = drift_header_layout(3, w);
        assert!(l.segmented && !l.compact_sql_button);
        // Too many tables: a select, whatever the width.
        assert!(!drift_header_layout(DRIFT_SEGMENTED_MAX + 1, w).segmented);
        // The segments overflow the pane: a select instead of clipping.
        let narrow = DriftHeaderWidths {
            available: 380.0,
            ..w
        };
        let l = drift_header_layout(3, narrow);
        assert!(!l.segmented);
        // The select fills its row, so the SQL button becomes an icon.
        assert!(l.compact_sql_button);
        // Segments fit but only on a row of their own, and the button
        // would not fit beside them.
        let mid = DriftHeaderWidths {
            available: 480.0,
            ..w
        };
        let l = drift_header_layout(3, mid);
        assert!(l.segmented && l.compact_sql_button);
        // Before the first measurement: segmented, full label.
        let l = drift_header_layout(2, DriftHeaderWidths::default());
        assert!(l.segmented && !l.compact_sql_button);
    }

    #[test]
    fn switching_mode_drops_identity_bound_data() {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.section = Section::Runs;
        st.reset_for(Mode::Live {
            account: "someone@example.com".into(),
        });
        assert_eq!(st.section, Section::Runs);
        assert!(st.inventory.ready().is_none());
        assert!(st.definitions.is_empty());
        assert!(st.snapshots.is_empty());
        assert!(st.selected.is_none());
        assert!(st.lineage.edges.is_empty());
    }

    #[test]
    fn filter_matches_type_id_and_workspace() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let all: usize = st.filtered_groups().iter().map(|(_, i)| i.len()).sum();
        st.filter = "datapipeline".into();
        let pipes: usize = st.filtered_groups().iter().map(|(_, i)| i.len()).sum();
        assert!(pipes > 0 && pipes < all);
        st.filter = "zzz-no-match".into();
        assert!(st.filtered_groups().is_empty());
    }

    #[test]
    fn run_filter_narrows() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let all = st.visible_runs().len();
        st.run_filter = RunFilter::Failed;
        let failed = st.visible_runs();
        assert!(!failed.is_empty() && failed.len() < all);
        assert!(failed.iter().all(|r| r.status == JobStatus::Failed));
    }

    #[test]
    fn run_item_filter_combines_with_status() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let runs = st.runs.ready().unwrap().clone();
        let items = st.run_items();
        assert!(items.len() > 1, "sample runs span several items");
        let item = runs
            .iter()
            .find(|r| r.status == JobStatus::Failed)
            .map(|r| r.item.clone())
            .unwrap();
        let filter_runs = |status: RunFilter, item: Option<&ResourceKey>| -> Vec<&JobInstance> {
            runs.iter()
                .filter(|r| run_passes(r, status, item))
                .collect()
        };
        let only = filter_runs(RunFilter::All, Some(&item));
        assert!(!only.is_empty() && only.len() < runs.len());
        assert!(only.iter().all(|r| r.item == item));
        let failed = filter_runs(RunFilter::Failed, Some(&item));
        assert!(!failed.is_empty());
        assert!(
            failed
                .iter()
                .all(|r| r.item == item && r.status == JobStatus::Failed)
        );
        assert_eq!(
            filter_runs(RunFilter::All, None).len(),
            runs.len(),
            "no item filter keeps every run"
        );
        st.run_item = Some(item.clone());
        let in_month = st.visible_runs().len();
        assert!(
            in_month <= only.len(),
            "the default period can hide older runs"
        );
        st.run_view.period = super::super::run_view::RunPeriod::All;
        assert_eq!(st.visible_runs().len(), only.len());
    }

    #[test]
    fn runs_and_snapshots_name_their_workspace() {
        let mut st = StudioState::new();
        st.load_sample(now());
        assert!(!st.runs_workspaces().is_empty());
        let snap_ws = st.snapshots_workspace().expect("snapshot workspace");
        assert_eq!(snap_ws.id, st.snapshots[st.after.unwrap()].workspace_id);
        st.runs = Load::NotLoaded;
        let sel_ws = st.selected.clone().unwrap().workspace_id;
        let shown: Vec<&str> = st.runs_workspaces().iter().map(|w| w.id.as_str()).collect();
        assert_eq!(shown, vec![sel_ws.as_str()]);
    }

    #[test]
    fn every_known_item_type_has_a_display_name() {
        use std::collections::HashSet;
        let known = [
            ItemType::Lakehouse,
            ItemType::Warehouse,
            ItemType::SqlEndpoint,
            ItemType::SqlDatabase,
            ItemType::MirroredDatabase,
            ItemType::Eventhouse,
            ItemType::KqlDatabase,
            ItemType::KqlQueryset,
            ItemType::KqlDashboard,
            ItemType::Eventstream,
            ItemType::DataPipeline,
            ItemType::CopyJob,
            ItemType::Dataflow,
            ItemType::Notebook,
            ItemType::SparkJobDefinition,
            ItemType::Environment,
            ItemType::SemanticModel,
            ItemType::Report,
            ItemType::GraphQlApi,
        ];
        let keys: HashSet<&str> = known
            .iter()
            .map(|ty| item_type_key(ty).unwrap_or_else(|| panic!("{ty:?} has no display name")))
            .collect();
        assert_eq!(keys.len(), known.len(), "display-name keys are distinct");
        assert_eq!(
            item_type_key(&ItemType::from_api("Reflex")),
            Some("fabric_studio.item_types.reflex")
        );
        assert_eq!(item_type_key(&ItemType::from_api("BrandNewThing")), None);
        assert_eq!(
            job_type_key("RunNotebook"),
            Some("fabric_studio.job_types.run_notebook")
        );
        assert_eq!(
            job_type_key("Pipeline"),
            Some("fabric_studio.job_types.pipeline")
        );
        assert_eq!(job_type_key("SomethingElse"), None);
    }

    #[test]
    fn workspace_heading_states_the_environment_once() {
        let ws = |name: &str| Workspace {
            id: "w".into(),
            display_name: name.into(),
            description: None,
            capacity_id: None,
            environment: sqlly_fabric::environment_from_name(name),
        };
        assert_eq!(
            workspace_heading(&ws("Larkspur Sales [Dev]")),
            ("Larkspur Sales".to_string(), Some(Environment::Dev))
        );
        assert_eq!(
            workspace_heading(&ws("sales-prod")),
            ("sales".to_string(), Some(Environment::Prod))
        );
        assert_eq!(
            workspace_heading(&ws("Test - Orders")),
            ("Orders".to_string(), Some(Environment::Test))
        );
        assert_eq!(
            workspace_heading(&ws("Larkspur Finance")),
            ("Larkspur Finance".to_string(), None)
        );
        // Nothing left after the token: keep the full name.
        assert_eq!(
            workspace_heading(&ws("[Prod]")),
            ("[Prod]".to_string(), Some(Environment::Prod))
        );
    }

    #[test]
    fn a_cycle_is_shown_once_under_the_row_that_closes_it() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let cycles = st.lineage.cycles();
        assert!(!cycles.is_empty(), "sample has a deliberate cycle");
        let member = cycles[0][0].clone();
        st.selected = Some(member.clone());
        let mut total = 0;
        for dir in [Direction::Upstream, Direction::Downstream] {
            let rows = st.lineage_rows_for(dir);
            let closures = st.cycle_closures(dir, &rows);
            assert!(closures.len() <= cycles.len());
            for (ix, target) in &closures {
                assert!(rows[*ix].in_cycle);
                // The loop leads back to the selected item or a row above.
                assert!(
                    target == &member || rows[..*ix].iter().any(|r| &r.key == target),
                    "closure points at an item already shown"
                );
            }
            total += closures.len();
        }
        assert!(total >= 1, "the loop through the selected item closes");
    }

    #[test]
    fn converging_paths_are_not_a_cycle() {
        // F feeds A and S; A feeds S. Upstream of S lists A and F; the
        // A<-F edge reaches a shown item but there is no loop.
        let mut st = StudioState::new();
        let k = |id: &str| ResourceKey {
            workspace_id: "ws".into(),
            item_id: id.into(),
        };
        let edge = |from: &str, to: &str| DependencyEdge {
            from: k(from),
            to: k(to),
            kind: sqlly_fabric::lineage::EdgeKind::Declared,
            evidence: String::new(),
            observed_at: now(),
        };
        st.lineage.edges = vec![edge("A", "S"), edge("F", "S"), edge("F", "A")];
        st.selected = Some(k("S"));
        let rows = st.lineage_rows_for(Direction::Upstream);
        assert_eq!(rows.len(), 2);
        assert!(st.cycle_closures(Direction::Upstream, &rows).is_empty());
        // Close a loop S -> F: now it shows once.
        st.lineage.edges.push(edge("S", "F"));
        let rows = st.lineage_rows_for(Direction::Upstream);
        assert_eq!(st.cycle_closures(Direction::Upstream, &rows).len(), 1);
    }

    #[test]
    fn leaving_the_sample_returns_to_what_was_there() {
        // Opened from first open: back to empty.
        let mut st = StudioState::new();
        st.load_sample(now());
        assert!(st.is_sample());
        st.leave_sample();
        assert_eq!(st.mode, Mode::Idle);
        assert!(matches!(st.inventory, Load::NotLoaded));

        // Opened over live data: the live inventory comes back.
        let mut st = StudioState::new();
        st.load_sample(now());
        let live_inv = st.inventory.ready().cloned().unwrap();
        st.before_sample = None;
        st.mode = Mode::Live {
            account: "a@example.com".into(),
        };
        st.runs = Load::Loading;
        st.load_sample(now());
        assert!(st.is_sample());
        st.load_sample(now()); // reopening keeps what was set aside
        st.leave_sample();
        assert!(matches!(st.mode, Mode::Live { .. }));
        assert_eq!(
            st.inventory.ready().map(|i| i.items.len()),
            Some(live_inv.items.len())
        );
        assert!(matches!(st.runs, Load::NotLoaded), "in-flight load settles");
    }

    #[test]
    fn zero_count_chips_are_dimmed_and_the_active_one_stands_out() {
        use ItemChange::*;
        assert_eq!(ChipState::of(Added, 0, None), ChipState::Empty);
        assert_eq!(ChipState::of(Added, 3, None), ChipState::Available);
        assert_eq!(ChipState::of(Added, 3, Some(Added)), ChipState::Active);
        // Active stays clearable even when the count is zero.
        assert_eq!(ChipState::of(Removed, 0, Some(Removed)), ChipState::Active);
        assert_eq!(ChipState::of(Removed, 2, Some(Added)), ChipState::Available);
    }

    #[test]
    fn diff_needs_two_distinct_snapshots() {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.after = st.before;
        st.recompute_diff();
        assert!(st.diff.is_none());
    }

    #[test]
    fn change_counts_filter_the_comparison() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let d = st.diff.clone().expect("sample diff");
        let all = diff_rows(&d, None);
        assert!(!all.is_empty());
        assert!(all.iter().all(|(_, i)| i.change != ItemChange::Unchanged));
        for change in [
            ItemChange::Added,
            ItemChange::Modified,
            ItemChange::Unchanged,
        ] {
            let rows = diff_rows(&d, Some(change));
            assert_eq!(rows.len(), d.count(change));
            assert!(
                rows.iter()
                    .all(|(ix, i)| i.change == change && d.items[*ix] == **i)
            );
        }
        st.toggle_change_filter(ItemChange::Added);
        assert_eq!(st.change_filter, Some(ItemChange::Added));
        st.toggle_change_filter(ItemChange::Modified);
        assert_eq!(st.change_filter, Some(ItemChange::Modified));
        st.toggle_change_filter(ItemChange::Modified);
        assert_eq!(st.change_filter, None);
        st.toggle_change_filter(ItemChange::Added);
        st.recompute_diff();
        assert_eq!(st.change_filter, None);
    }

    #[test]
    fn selecting_a_lakehouse_binds_its_drift_table() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let targets = st.drift.ready().unwrap().clone();
        assert!(!targets.is_empty());
        let target = targets.last().unwrap();
        st.selected_table = usize::MAX;
        st.select_item(target.lakehouse.clone());
        assert_eq!(
            targets.iter().position(|t| t.lakehouse == target.lakehouse),
            Some(st.selected_table)
        );
        // An item with no drift table leaves the chosen table alone.
        let other = st
            .inventory
            .ready()
            .unwrap()
            .items
            .iter()
            .find(|i| targets.iter().all(|t| t.lakehouse != i.key))
            .unwrap()
            .key
            .clone();
        st.selected_table = 0;
        st.select_item(other);
        assert_eq!(st.selected_table, 0);
    }

    #[test]
    fn sample_flags_items_without_a_sample_definition() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let inv = st.inventory.ready().unwrap().clone();
        let with = inv
            .items
            .iter()
            .find(|i| matches!(st.definitions.get(&i.key), Some(Load::Ready(_))))
            .unwrap();
        assert!(!st.sample_definition_missing(with));
        let denied = inv
            .items
            .iter()
            .find(|i| matches!(st.definitions.get(&i.key), Some(Load::Failed(_))))
            .unwrap();
        assert!(!st.sample_definition_missing(denied), "denial is a demo");
        let missing = inv.items.iter().find(|i| {
            !st.definitions.contains_key(&i.key)
                && sqlly_fabric::documented_support(
                    &i.item_type,
                    sqlly_fabric::Operation::ReadDefinition,
                ) != sqlly_fabric::Support::NotSupported
        });
        if let Some(missing) = missing {
            assert!(st.sample_definition_missing(missing));
            let item = missing.clone();
            st.mode = Mode::Live {
                account: "a@example.com".into(),
            };
            assert!(!st.sample_definition_missing(&item), "live loads it");
        }
    }

    #[test]
    fn runs_environment_column_needs_several_workspaces() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let runs = st.runs.ready().unwrap().clone();
        let ws: BTreeSet<&str> = runs.iter().map(|r| r.item.workspace_id.as_str()).collect();
        assert!(ws.len() > 1, "sample runs span Dev and Prod");
        assert!(st.runs_environment_column());
        let envs: std::collections::HashSet<Option<Environment>> =
            runs.iter().map(|r| st.run_environment(r)).collect();
        assert!(envs.len() > 1, "runs carry different environments");
        // One workspace in scope: no column.
        let first = runs[0].item.workspace_id.clone();
        st.runs = Load::Ready(
            runs.into_iter()
                .filter(|r| r.item.workspace_id == first)
                .collect(),
        );
        assert!(!st.runs_environment_column());
    }

    #[test]
    fn run_reason_shows_only_failures() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let runs = st.runs.ready().unwrap().clone();
        let mut run = runs[0].clone();
        run.status = JobStatus::Failed;
        run.failure_message = Some("Spark session timed out".into());
        assert_eq!(
            run_reason(&run),
            RunReason::Failure("Spark session timed out".into())
        );
        run.failure_message = None;
        run.failure_code = Some("E42".into());
        assert_eq!(run_reason(&run), RunReason::Failure("E42".into()));
        run.failure_code = None;
        assert_eq!(run_reason(&run), RunReason::None);
        for status in [
            JobStatus::InProgress,
            JobStatus::NotStarted,
            JobStatus::Unknown("Throttled".into()),
        ] {
            run.status = status;
            assert_eq!(run_reason(&run), RunReason::None);
        }
        run.status = JobStatus::Completed;
        assert_eq!(run_reason(&run), RunReason::None);
    }

    #[test]
    fn a_long_message_ending_on_a_letter_looks_cut_short() {
        let long = "Column type mismatch for CustomerId: ".repeat(6);
        assert!(looks_cut_short(&format!("{long}lon")));
        assert!(!looks_cut_short(&format!("{long}long.")));
        assert!(!looks_cut_short(&format!("{long})")));
        assert!(!looks_cut_short("Spark session timed out"));
    }

    #[test]
    fn pipeline_notebook_runs_have_a_readable_type() {
        assert_eq!(
            job_type_key("PipelineRunNotebook"),
            Some("fabric_studio.job_types.pipeline_run_notebook")
        );
    }

    #[test]
    fn listing_failures_map_to_distinct_sentences() {
        use std::collections::HashSet;
        let kinds = [
            ListingFailure::NoAccess,
            ListingFailure::SignInExpired,
            ListingFailure::NotFound,
            ListingFailure::Throttled,
            ListingFailure::Other,
        ];
        let keys: HashSet<&str> = kinds.iter().map(|k| listing_failure_key(*k)).collect();
        assert_eq!(keys.len(), kinds.len());
        let mut st = StudioState::new();
        st.load_sample(now());
        let failed = &st.inventory.ready().unwrap().failed_workspaces[0];
        assert_eq!(
            listing_failure_key(failed.kind),
            "fabric_studio.inventory.failed_no_access"
        );
    }

    #[test]
    fn picking_a_snapshot_for_the_other_role_swaps_the_pair() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let (b, a) = (st.before.unwrap(), st.after.unwrap());
        st.set_before(a);
        assert_eq!((st.before, st.after), (Some(a), Some(b)));
        assert!(st.diff.is_some());
        st.set_after(a);
        assert_eq!((st.before, st.after), (Some(b), Some(a)));
    }

    #[test]
    fn step_index_clamps_and_starts_from_the_matching_end() {
        assert_eq!(step_index(None, 0, 1), None);
        assert_eq!(step_index(Some(3), 0, -1), None);
        assert_eq!(step_index(None, 4, 1), Some(0));
        assert_eq!(step_index(None, 4, -1), Some(3));
        assert_eq!(step_index(Some(1), 4, 1), Some(2));
        assert_eq!(step_index(Some(1), 4, -1), Some(0));
        assert_eq!(step_index(Some(0), 4, -1), Some(0));
        assert_eq!(step_index(Some(3), 4, 1), Some(3));
        // A cursor left past the end by a narrower filter restarts.
        assert_eq!(step_index(Some(9), 4, 1), Some(0));
        assert_eq!(step_index(Some(9), 4, -1), Some(3));
    }

    #[test]
    fn arrows_step_through_items_skipping_workspace_headings() {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.selected = None;
        let keys = st.inventory_keys();
        assert!(keys.len() > 2);
        let groups = st.filtered_groups();
        assert!(groups.len() > 1, "sample spans several workspaces");
        // The first item of the second workspace follows the last of the first.
        let first_len = groups[0].1.len();
        let second_first = groups[1].1[0].key.clone();
        drop(groups);

        assert!(st.move_inventory(1));
        assert_eq!(st.selected.as_ref(), Some(&keys[0]));
        assert!(!st.move_inventory(-1), "stops at the top");
        for _ in 0..first_len {
            st.move_inventory(1);
        }
        assert_eq!(st.selected.as_ref(), Some(&second_first));
        for _ in 0..keys.len() + 2 {
            st.move_inventory(1);
        }
        assert_eq!(st.selected.as_ref(), keys.last(), "stops at the bottom");

        // Enter only picks a row when none is selected.
        assert!(!st.activate_inventory());
        st.selected = None;
        assert!(st.activate_inventory());
        assert_eq!(st.selected.as_ref(), Some(&keys[0]));

        // The filter narrows the rows the arrows visit.
        st.filter = st.selected_item().unwrap().display_name.clone();
        let narrowed = st.inventory_keys();
        assert!(narrowed.len() < keys.len());
        st.selected = None;
        st.move_inventory(-1);
        assert_eq!(st.selected.as_ref(), narrowed.last());
    }

    #[test]
    fn run_cursor_moves_and_enter_toggles_the_detail() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let ids: Vec<String> = st.visible_runs().iter().map(|r| r.id.clone()).collect();
        assert!(ids.len() > 1);
        st.selected_run = None;
        st.run_cursor = None;
        assert!(!st.toggle_run(), "nothing under the cursor yet");
        assert!(st.move_run(1));
        assert_eq!(st.run_cursor.as_ref(), Some(&ids[0]));
        assert_eq!(st.selected_run, None, "moving does not open a detail");
        assert!(st.toggle_run());
        assert_eq!(st.selected_run.as_ref(), Some(&ids[0]));
        // An open detail follows the cursor.
        st.move_run(1);
        assert_eq!(st.selected_run.as_ref(), Some(&ids[1]));
        assert!(st.toggle_run());
        assert_eq!(st.selected_run, None);
        assert_eq!(st.run_cursor.as_ref(), Some(&ids[1]));
    }

    #[test]
    fn diff_cursor_visits_listed_changes_and_enter_expands() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let rows: Vec<usize> = diff_rows(st.diff.as_ref().unwrap(), None)
            .into_iter()
            .map(|(ix, _)| ix)
            .collect();
        assert!(!rows.is_empty());
        assert!(!st.toggle_diff());
        assert!(st.move_diff(1));
        assert_eq!(st.diff_cursor, Some(rows[0]));
        assert!(st.toggle_diff());
        assert!(st.expanded_diffs.contains(&rows[0]));
        assert!(st.toggle_diff());
        assert!(!st.expanded_diffs.contains(&rows[0]));
        st.move_diff(-1);
        assert_eq!(st.diff_cursor, Some(rows[0]), "stops at the top");
        st.recompute_diff();
        assert_eq!(st.diff_cursor, None, "a new comparison starts fresh");
    }

    #[test]
    fn changing_the_filter_keeps_expansions_that_stay_listed() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let d = st.diff.clone().unwrap();
        let modified: Vec<usize> = diff_rows(&d, Some(ItemChange::Modified))
            .into_iter()
            .map(|(ix, _)| ix)
            .collect();
        let removed: Vec<usize> = diff_rows(&d, Some(ItemChange::Removed))
            .into_iter()
            .map(|(ix, _)| ix)
            .collect();
        assert!(!modified.is_empty() && !removed.is_empty());
        st.expanded_diffs.insert(modified[0]);
        st.expanded_diffs.insert(removed[0]);
        st.toggle_fold(modified[0], 0, 0);
        st.diff_cursor = Some(modified[0]);
        st.set_change_filter(Some(ItemChange::Modified));
        assert!(st.expanded_diffs.contains(&modified[0]), "still listed");
        assert!(!st.expanded_diffs.contains(&removed[0]), "filtered out");
        assert!(st.expanded_folds.contains(&(modified[0], 0, 0)));
        assert_eq!(st.diff_cursor, Some(modified[0]));
        // Back to every change: the Modified row was listed all along.
        st.toggle_change_filter(ItemChange::Modified);
        assert_eq!(st.change_filter, None);
        assert!(st.expanded_diffs.contains(&modified[0]));
        st.set_change_filter(Some(ItemChange::Removed));
        assert!(st.expanded_diffs.is_empty());
        assert!(st.expanded_folds.is_empty());
        assert_eq!(st.diff_cursor, None, "cursor row is hidden");
    }

    #[test]
    fn chip_keys_step_through_all_and_kinds_with_items() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let d = st.diff.clone().unwrap();
        assert_eq!(ChipState::all(None), ChipState::Active);
        assert_eq!(
            ChipState::all(Some(ItemChange::Added)),
            ChipState::Available
        );
        assert!(!st.step_change_filter(-1), "All is the first stop");
        let mut seen = vec![st.change_filter];
        while st.step_change_filter(1) {
            seen.push(st.change_filter);
        }
        let expected: Vec<Option<ItemChange>> = std::iter::once(None)
            .chain(CHIP_ORDER.into_iter().filter(|c| d.count(*c) > 0).map(Some))
            .collect();
        assert_eq!(seen, expected);
        assert!(st.step_change_filter(-1));
    }

    #[test]
    fn swapping_the_pair_flags_and_fixes_a_backwards_comparison() {
        let mut st = StudioState::new();
        st.load_sample(now());
        assert!(!st.before_is_newer());
        let added = st.diff.as_ref().unwrap().count(ItemChange::Added);
        let removed = st.diff.as_ref().unwrap().count(ItemChange::Removed);
        st.swap_pair();
        assert!(st.before_is_newer());
        let d = st.diff.as_ref().unwrap();
        assert_eq!(
            (d.count(ItemChange::Added), d.count(ItemChange::Removed)),
            (removed, added)
        );
        st.swap_pair();
        assert!(!st.before_is_newer());
    }

    #[test]
    fn drifted_tables_lead_the_select() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let targets = st.drift.ready().unwrap().clone();
        let order = drift_select_order(&targets);
        assert_eq!(order.len(), targets.len());
        let counts: Vec<usize> = order
            .iter()
            .map(|&ix| targets[ix].report.difference_count())
            .collect();
        assert!(counts.windows(2).all(|w| w[0] >= w[1]));
    }

    #[test]
    fn inspector_jump_leads_back_to_the_item_once() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let keys = st.inventory_keys();
        st.select_item(keys[1].clone());
        st.jump_from_inspector(Section::Runs);
        assert_eq!(st.section, Section::Runs);
        assert_eq!(st.back_to.as_ref(), Some(&keys[1]));
        st.selected = Some(keys[0].clone());
        assert!(st.go_back());
        assert_eq!(st.section, Section::Inventory);
        assert_eq!(st.selected.as_ref(), Some(&keys[1]));
        assert_eq!(st.back_to, None);
        st.section = Section::Lineage;
        assert!(!st.go_back(), "one step only");
        assert_eq!(st.section, Section::Lineage);
    }

    #[test]
    fn filter_moves_a_hidden_selection_to_the_first_match_or_clears_it() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let selected = st.selected.clone().expect("sample selects an item");
        // A filter that keeps the selection leaves it alone.
        let name = st.selected_item().unwrap().display_name.clone();
        st.set_filter(name.to_lowercase());
        assert_eq!(st.selected.as_ref(), Some(&selected));
        // A filter that hides it moves it to the first match.
        st.set_filter("eventstream".into());
        let keys = st.inventory_keys();
        assert!(!keys.is_empty());
        assert_eq!(st.selected.as_ref(), Some(&keys[0]));
        assert!(st.selected_item().is_some());
        // No match: nothing selected, so the inspector shows its empty state.
        st.set_filter("zzz-no-match".into());
        assert_eq!(st.selected, None);
        assert!(st.selected_item().is_none());
        // Clearing the filter never changes the selection.
        st.select_item(selected.clone());
        st.set_filter(String::new());
        assert_eq!(st.selected.as_ref(), Some(&selected));
    }

    #[test]
    fn first_run_owns_the_centre_until_something_loads() {
        let mut st = StudioState::new();
        assert!(st.shows_first_run());
        st.section = Section::Runs;
        assert!(!st.shows_first_run(), "Job runs draws its own state");
        st.section = Section::Definition;
        assert!(st.shows_first_run());
        st.load_sample(now());
        assert!(!st.shows_first_run());
    }

    #[test]
    fn sample_opens_on_an_item_with_a_definition() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let item = st.selected_item().expect("selected");
        assert!(matches!(
            st.definitions.get(&item.key),
            Some(Load::Ready(_))
        ));
    }

    #[test]
    fn definition_picker_lists_readable_types_with_sample_gaps_last() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let groups = st.definition_picker_groups();
        assert!(!groups.is_empty());
        for (_, items) in &groups {
            assert!(items.iter().all(|(i, _)| {
                sqlly_fabric::documented_support(
                    &i.item_type,
                    sqlly_fabric::Operation::ReadDefinition,
                ) != sqlly_fabric::Support::NotSupported
            }));
            let first_missing = items.iter().position(|(_, m)| *m).unwrap_or(items.len());
            assert!(items[first_missing..].iter().all(|(_, m)| *m), "gaps last");
            for (i, missing) in items {
                assert_eq!(*missing, st.sample_definition_missing(i));
            }
        }
    }

    #[test]
    fn definition_arrows_step_parts_and_sample_items() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let key = st.selected.clone().unwrap();
        let Some(Load::Ready(def)) = st.definitions.get(&key) else {
            panic!("showcase item has a definition");
        };
        let paths: Vec<String> = def.parts.iter().map(|p| p.path.clone()).collect();
        if paths.len() > 1 {
            assert!(st.move_definition(1));
            assert_eq!(st.selected_part.as_deref(), Some(paths[1].as_str()));
            assert!(st.move_definition(-1));
            assert_eq!(st.selected_part.as_deref(), Some(paths[0].as_str()));
            assert!(!st.move_definition(-1), "stops at the top");
        }
        assert!(st.current_part_text().is_some());
        assert!(!st.activate_definition(), "Enter does nothing on parts");

        // An item the sample has no definition for: arrows walk the offered
        // sample items and Enter opens the one under the cursor.
        let inv = st.inventory.ready().unwrap().clone();
        let Some(missing) = inv.items.iter().find(|i| st.sample_definition_missing(i)) else {
            return;
        };
        st.select_item(missing.key.clone());
        assert!(st.current_part_text().is_none());
        let offered: Vec<ResourceKey> = st
            .items_with_definitions()
            .iter()
            .map(|i| i.key.clone())
            .collect();
        assert!(st.move_definition(1));
        assert_eq!(st.sample_item_cursor.as_ref(), Some(&offered[0]));
        assert!(st.activate_definition());
        assert_eq!(st.selected.as_ref(), Some(&offered[0]));
        assert_eq!(st.sample_item_cursor, None);
    }

    #[test]
    fn middle_ellipsis_keeps_both_ends_of_long_ids() {
        let id = "3f2a9c1e-0b4d-4e8a-9f61-5c2d7e8b7b40";
        assert_eq!(middle_ellipsis(id, 8, 4), "3f2a9c1e\u{2026}7b40");
        assert_eq!(middle_ellipsis("short", 8, 4), "short");
        assert_eq!(middle_ellipsis("abcdefghijklm", 8, 4), "abcdefghijklm");
        assert_eq!(middle_ellipsis("äöüäöüäöüäöüäöü", 2, 2), "äö\u{2026}öü");
    }

    #[test]
    fn active_filter_keeps_every_run_without_an_outcome() {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.run_filter = RunFilter::Active;
        let active = st.visible_runs();
        let statuses: Vec<&JobStatus> = active.iter().map(|r| &r.status).collect();
        assert!(statuses.contains(&&JobStatus::InProgress));
        assert!(statuses.contains(&&JobStatus::NotStarted));
        assert!(statuses.iter().any(|s| matches!(s, JobStatus::Unknown(_))));
        assert!(active.iter().all(|r| !r.status.is_terminal()));
    }

    #[test]
    fn a_clicked_run_stays_open_until_esc() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let id = st.visible_runs()[1].id.clone();
        st.open_run(&id);
        st.open_run(&id);
        assert_eq!(st.selected_run.as_ref(), Some(&id));
        assert!(st.close_run());
        assert_eq!(st.selected_run, None);
        assert_eq!(st.run_cursor.as_ref(), Some(&id));
        assert!(!st.close_run());
    }

    #[test]
    fn a_failure_naming_a_drift_table_leads_to_schema_drift() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let failed = st
            .runs
            .ready()
            .unwrap()
            .iter()
            .find(|r| {
                r.failure_message
                    .as_deref()
                    .is_some_and(|m| m.contains("GoldLakehouse.orders"))
            })
            .cloned()
            .expect("sample GoldLoad failure");
        let msg = failed.failure_message.as_deref().unwrap();
        let ix = st
            .drift_target_for_message(msg, &failed.item.workspace_id)
            .expect("names a drift table");
        let target = &st.drift.ready().unwrap()[ix];
        assert_eq!(target.report.table, "orders");
        assert_eq!(
            st.inventory
                .ready()
                .unwrap()
                .item(&target.lakehouse)
                .unwrap()
                .display_name,
            "GoldLakehouse"
        );
        // A table name inside a longer word is not a match.
        assert_eq!(
            st.drift_target_for_message("reorders failed", &failed.item.workspace_id),
            None
        );
        assert_eq!(
            st.drift_target_for_message("Spark session did not start.", "x"),
            None
        );
        let lakehouse = target.lakehouse.clone();
        st.section = Section::Runs;
        assert!(st.open_drift_target(ix));
        assert_eq!(st.section, Section::Drift);
        assert_eq!(st.selected_table, ix);
        assert_eq!(st.selected.as_ref(), Some(&lakehouse));
    }

    #[test]
    fn lineage_reroots_leave_a_trail_back() {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.section = Section::Lineage;
        let root = st.selected.clone().unwrap();
        st.lineage_direction = Direction::Downstream;
        let mut first = st.lineage_rows();
        if first.is_empty() {
            st.lineage_direction = Direction::Upstream;
            first = st.lineage_rows();
        }
        let next = first[0].key.clone();
        // Enter with no cursor lands on the first row; Enter again re-roots.
        assert!(st.activate_lineage());
        assert_eq!(st.lineage_cursor.as_ref(), Some(&next));
        assert!(st.activate_lineage());
        assert_eq!(st.selected.as_ref(), Some(&next));
        assert_eq!(st.lineage_trail(), std::slice::from_ref(&root));
        // Back (Alt+Left) returns to the root with the cursor on where it came from.
        assert!(st.go_back());
        assert_eq!(st.section, Section::Lineage);
        assert_eq!(st.selected.as_ref(), Some(&root));
        assert_eq!(st.lineage_cursor.as_ref(), Some(&next));
        assert!(st.lineage_trail().is_empty());
        // Selecting elsewhere drops the trail.
        assert!(st.reroot_lineage(next.clone()));
        st.select_item(root.clone());
        assert!(st.lineage_trail().is_empty());
        assert!(!st.lineage_back());
    }

    #[test]
    fn breadcrumbs_jump_back_several_steps() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let keys: Vec<ResourceKey> = st
            .inventory
            .ready()
            .unwrap()
            .items
            .iter()
            .take(4)
            .map(|i| i.key.clone())
            .collect();
        st.select_item(keys[0].clone());
        for k in &keys[1..] {
            assert!(st.reroot_lineage(k.clone()));
        }
        assert_eq!(st.lineage_trail(), &keys[..3]);
        assert!(st.lineage_back_to(1));
        assert_eq!(st.selected.as_ref(), Some(&keys[1]));
        assert_eq!(st.lineage_trail(), &keys[..1]);
        assert!(!st.lineage_back_to(5));
    }

    #[test]
    fn lineage_keys_switch_direction_and_clear_the_cursor() {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.lineage_cursor = st.selected.clone();
        assert!(st.set_lineage_direction(Direction::Downstream));
        assert_eq!(st.lineage_cursor, None);
        assert!(!st.set_lineage_direction(Direction::Downstream));
    }

    #[test]
    fn lineage_gaps_say_why_each_item_was_not_inspected() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let inv = st.inventory.ready().unwrap().clone();
        let prod = inv
            .workspaces
            .iter()
            .find(|w| w.display_name.contains("Prod"))
            .unwrap()
            .id
            .clone();
        let gaps = st.lineage_gaps(&prod);
        assert!(!gaps.is_empty());
        assert!(gaps.iter().any(|(_, g)| *g == LineageGap::NoPermission));
        assert!(gaps.iter().all(|(k, _)| !st.lineage.inspected.contains(k)));
        // The sample never offers a definition load.
        assert!(gaps.iter().all(|(_, g)| *g != LineageGap::NotLoaded));
        assert!(st.lineage_loadable(&prod).is_empty());
        // Live: a supported item with nothing loaded yet is loadable.
        st.mode = Mode::Live {
            account: "a@example.com".into(),
        };
        let loadable = st.lineage_loadable(&prod);
        assert!(!loadable.is_empty());
        for k in &loadable {
            let item = inv.item(k).unwrap();
            assert_ne!(
                sqlly_fabric::documented_support(
                    &item.item_type,
                    sqlly_fabric::Operation::ReadDefinition
                ),
                sqlly_fabric::Support::NotSupported
            );
        }
    }

    #[test]
    fn scope_groups_merge_environments_of_one_workspace_name() {
        let ws = |id: &str, name: &str| Workspace {
            id: id.into(),
            display_name: name.into(),
            description: None,
            capacity_id: None,
            environment: sqlly_fabric::environment_from_name(name),
        };
        let dev = ws("1", "Larkspur Sales [Dev]");
        let prod = ws("2", "Larkspur Sales [Prod]");
        let rt = ws("3", "Larkspur Realtime");
        let plain = ws("4", "Larkspur Sales");
        assert_eq!(
            scope_groups(&[&dev, &prod, &rt, &plain]),
            vec![
                (
                    "Larkspur Sales".to_string(),
                    vec![Environment::Dev, Environment::Prod]
                ),
                ("Larkspur Realtime".to_string(), vec![]),
                ("Larkspur Sales".to_string(), vec![]),
            ]
        );
    }

    #[test]
    fn whole_word_matches_only() {
        assert!(contains_word("table goldlakehouse.orders has", "orders"));
        assert!(contains_word("'orders'", "orders"));
        assert!(!contains_word("reorders", "orders"));
        assert!(!contains_word("orders_v2", "orders"));
        assert!(!contains_word("anything", ""));
    }

    #[test]
    fn items_are_found_through_the_index_and_the_revision_moves() {
        let mut st = StudioState::new();
        let before = st.inv_rev;
        st.load_sample(now());
        assert!(st.inv_rev > before);
        let inv = st.inventory.ready().unwrap();
        for item in &inv.items {
            assert_eq!(st.item(&item.key), Some(item));
        }
        let missing = ResourceKey {
            workspace_id: "no-such-workspace".into(),
            item_id: "no-such-item".into(),
        };
        assert_eq!(st.item(&missing), None);
        let rev = st.inv_rev;
        st.set_inventory(Load::NotLoaded);
        assert!(st.inv_rev > rev);
        assert_eq!(st.item(&inv_first_key()), None);
    }

    fn inv_first_key() -> ResourceKey {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.inventory.ready().unwrap().items[0].key.clone()
    }

    #[test]
    fn revisions_never_repeat_across_sample_and_reset() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let sample = st.revs();
        st.leave_sample();
        let left = st.revs();
        assert!(left.iter().zip(sample).all(|(l, s)| *l > s));
        st.reset_for(Mode::Idle);
        assert!(st.revs().iter().zip(left).all(|(n, l)| *n > l));
    }

    #[test]
    fn the_chosen_drift_table_stays_chosen_when_the_list_is_rebuilt() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let targets = st.drift.ready().unwrap().clone();
        assert!(targets.len() > 1, "the sample has several drift tables");
        st.selected_table = targets.len() - 1;
        let chosen = targets.last().unwrap().clone();
        let rev = st.drift_rev;
        // The same tables in the opposite order, as a re-read can leave them.
        let reversed: Vec<DriftTarget> = targets.iter().rev().cloned().collect();
        st.set_drift_targets(reversed);
        assert!(st.drift_rev > rev);
        assert_eq!(st.selected_table, 0);
        assert_eq!(st.drift.ready().unwrap()[st.selected_table], chosen);
        // A chosen table that is gone falls back to the first table.
        let without: Vec<DriftTarget> = targets.iter().filter(|t| **t != chosen).cloned().collect();
        st.set_drift_targets(without);
        assert_eq!(st.selected_table, 0);
    }

    #[test]
    fn stored_snapshots_are_added_at_once_and_compared_once() {
        let mut sample = StudioState::new();
        sample.load_sample(now());
        let stored: Vec<Snapshot> = sample
            .snapshots
            .iter()
            .map(|s| Snapshot::clone(s))
            .collect();
        assert!(stored.len() >= 2);
        let mut st = StudioState::new();
        let (snap_rev, diff_rev) = (st.snap_rev, st.diff_rev);
        st.extend_snapshots(stored.clone());
        assert_eq!(st.snap_rev, snap_rev + 1);
        assert_eq!(
            st.diff_rev,
            diff_rev + 1,
            "one comparison, not one per snapshot"
        );
        assert_eq!(st.after, Some(stored.len() - 1));
        assert_eq!(st.before, Some(stored.len() - 2));
        assert!(st.diff.is_some());
        // Nothing stored changes nothing.
        st.extend_snapshots(Vec::new());
        assert_eq!(st.snap_rev, snap_rev + 1);
    }

    #[test]
    fn a_deferred_comparison_waits_for_its_result_and_drops_a_stale_one() {
        let mut sample = StudioState::new();
        sample.load_sample(now());
        let stored: Vec<Snapshot> = sample
            .snapshots
            .iter()
            .map(|s| Snapshot::clone(s))
            .collect();
        let mut st = StudioState::new();
        st.defer_diff = true;
        st.extend_snapshots(stored);
        assert!(st.diff.is_none() && st.diff_pending);
        let job = st.diff_job().expect("a pair is waiting to be compared");
        let stale_rev = job.rev;
        let diff = job.run();
        // The user swaps the pair before the result arrives.
        st.swap_pair();
        assert!(!st.apply_diff(stale_rev, diff.clone()));
        assert!(st.diff.is_none() && st.diff_pending);
        let job = st.diff_job().unwrap();
        assert!(st.apply_diff(job.rev, job.run()));
        assert!(st.diff.is_some() && !st.diff_pending);
        assert!(st.diff_job().is_none());
        // Without deferral the comparison is there at once.
        st.defer_diff = false;
        st.swap_pair();
        assert!(st.diff.is_some() && !st.diff_pending);
    }

    #[test]
    fn choosing_another_pair_or_dismissing_clears_a_failed_capture() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let failed = || Load::Failed(Failure::SignInRequired);
        st.capture = failed();
        st.swap_pair();
        assert_eq!(st.capture, Load::NotLoaded);
        st.capture = failed();
        st.set_before(st.after.unwrap());
        assert_eq!(st.capture, Load::NotLoaded);
        st.capture = failed();
        st.set_after(st.before.unwrap());
        assert_eq!(st.capture, Load::NotLoaded);
        st.capture = failed();
        st.dismiss_capture_failure();
        assert_eq!(st.capture, Load::NotLoaded);
        // A capture that is running is not a failure to dismiss.
        st.capture = Load::Loading;
        st.dismiss_capture_failure();
        assert!(st.capture.is_loading());
    }

    #[test]
    fn not_compared_has_its_own_chip_before_unchanged() {
        let at = |c| CHIP_ORDER.iter().position(|x| *x == c).unwrap();
        assert!(at(ItemChange::Inaccessible) < at(ItemChange::NotCompared));
        assert_eq!(at(ItemChange::NotCompared) + 1, at(ItemChange::Unchanged));
        assert_eq!(at(ItemChange::Unchanged), CHIP_ORDER.len() - 1);
    }

    #[test]
    fn lineage_built_from_shared_parts_matches_the_direct_build() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let inv = st.inventory.ready().unwrap();
        let declared = sqlly_fabric::sample::sample_tenant(now()).declared_edges;
        let direct = build_lineage(inv, &st.definitions, declared.clone(), now());
        let shared = build_lineage_from(
            &inv.items,
            &loaded_definitions(&st.definitions),
            declared,
            now(),
        );
        assert_eq!(direct.edges, shared.edges);
        assert_eq!(direct.inspected, shared.inspected);
        assert!(!shared.edges.is_empty());
    }

    #[test]
    fn workspace_items_keep_type_then_name_order_and_duplicate_ids_do_not_panic() {
        let mut st = StudioState::new();
        st.load_sample(now());
        for (_, items) in st.filtered_groups() {
            let keys: Vec<_> = items
                .iter()
                .map(|i| (i.item_type.clone(), i.display_name.to_lowercase()))
                .collect();
            let mut sorted = keys.clone();
            sorted.sort();
            assert_eq!(keys, sorted);
        }
        let total: usize = st.filtered_groups().iter().map(|(_, i)| i.len()).sum();
        assert_eq!(total, st.inventory.ready().unwrap().items.len());
    }
}
