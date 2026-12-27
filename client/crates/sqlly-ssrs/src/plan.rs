//! What a copy, import or deploy would do to one server. Nothing is written
//! without a plan, and a plan writes nothing.

use std::collections::{BTreeMap, BTreeSet};

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::error::{Result, SsrsError};
use crate::library::{Library, Login, PortalItems, ReportServer, Wanted};
use crate::model::{
    CatalogItem, CredentialRetrieval, DataSetReference, DataSourceBinding, DataSourceDefinition,
    ItemDataSource, ItemKind, ServerInfo, Subscription, parent_path, path_key,
};
use crate::rdl;
use crate::report::{NameIndex, in_scope};
use crate::say;
use crate::secret::Secret;
use crate::state::{
    Difference, ItemState, differences, read_state, same_binding, same_name, same_subscription,
};
use crate::text::Text;

const PARALLEL_READS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OverwritePolicy {
    /// What is on the target stays as it is.
    #[default]
    Skip,
    /// Items that differ are backed up and then replaced.
    Overwrite,
}

/// How far an earlier run got with an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reached {
    /// Nothing was sent.
    #[default]
    Nothing,
    /// The first step was sent and never answered.
    Unknown,
    /// The server confirmed the first step.
    Written,
}

/// A subscription a run created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnSubscription {
    pub id: String,
    /// It was to be turned off, and the server did not confirm that.
    #[serde(default)]
    pub left_on: bool,
}

/// One item a retry may write.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RetryItem {
    /// Empty for a folder above the target folder.
    pub source_path: String,
    /// On the target.
    pub path: String,
    /// `None` when the item could not even be read at the source.
    pub kind: Option<ItemKind>,
    pub reached: Reached,
    /// Digest of what the earlier run was going to replace.
    pub before: Option<String>,
    /// Only these may be turned off.
    pub subscriptions: Vec<OwnSubscription>,
    /// Ids on the target before the first run.
    pub subscriptions_before: Vec<String>,
    /// Digest of the item at the source, as the earlier run took it.
    pub source_digest: Option<String>,
    /// Digest of the definition the earlier run sent, or was going to.
    pub writing: Option<String>,
    /// The server confirmed everything that is set after the definition,
    /// logins included. Reading them back does not tell.
    pub set_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct TransferOptions {
    /// Folders or items to take; empty means everything.
    pub scope: Vec<String>,
    /// Also take the data sources, datasets, linked and sub reports the chosen
    /// items need.
    pub dependencies: bool,
    /// Folder on the target everything goes under; empty or `/` for the root.
    pub target_folder: String,
    pub policy: OverwritePolicy,
    /// Set for a retry: exactly these items, whatever `scope` and
    /// `dependencies` say. What was begun is finished whatever the policy says,
    /// unless somebody else has changed it since.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry: Option<Vec<RetryItem>>,
    /// Retry with items that changed at the source since the earlier run, and
    /// replace what that run wrote of them. Never saved: it is asked each time.
    #[serde(skip)]
    pub current_source: bool,
    /// Replace shared data sources that are already there. Off by default:
    /// they usually differ between servers on purpose.
    pub overwrite_data_sources: bool,
    pub parameters: bool,
    pub security: bool,
    pub subscriptions: bool,
    /// Leave copied subscriptions turned on.
    pub enable_subscriptions: bool,
}

impl Default for TransferOptions {
    fn default() -> Self {
        Self {
            scope: Vec::new(),
            dependencies: true,
            target_folder: String::new(),
            policy: OverwritePolicy::Skip,
            retry: None,
            current_source: false,
            overwrite_data_sources: false,
            parameters: true,
            security: false,
            subscriptions: false,
            enable_subscriptions: false,
        }
    }
}

impl TransferOptions {
    pub fn wanted(&self) -> Wanted {
        Wanted {
            security: self.security,
            subscriptions: self.subscriptions,
        }
    }

    pub(crate) fn map_path(&self, path: &str) -> String {
        let root = self.target_folder.trim().trim_end_matches('/');
        if root.is_empty() {
            path.to_owned()
        } else {
            format!("/{}{path}", root.trim_start_matches('/'))
        }
    }

    fn may_overwrite(&self, kind: ItemKind) -> bool {
        self.policy == OverwritePolicy::Overwrite
            && (kind != ItemKind::DataSource || self.overwrite_data_sources)
    }

    pub(crate) fn retried(&self, path: &str) -> Option<&RetryItem> {
        self.retry
            .iter()
            .flatten()
            .find(|r| path_key(&r.path) == path_key(path))
    }

    /// The item, when an earlier run began to write it.
    pub(crate) fn begun(&self, path: &str) -> Option<&RetryItem> {
        self.retried(path).filter(|r| r.reached != Reached::Nothing)
    }

    /// What to say when the item is, or may be, another one now than the
    /// earlier run took. An item that run could not read at all is not: no
    /// server has got any version of it.
    pub(crate) fn source_changed(&self, path: &str, digest: &str) -> Option<SourceVersion> {
        let earlier = self.retried(path)?;
        match &earlier.source_digest {
            Some(earlier) => (earlier != digest).then_some(SourceVersion::Newer),
            None => earlier.kind.map(|_| SourceVersion::Unknown),
        }
    }

    /// Whether this run may write the item at all.
    pub(crate) fn covers(&self, source_path: &str, path: &str) -> bool {
        self.retry.is_none()
            || self
                .retried(path)
                .is_some_and(|r| path_key(&r.source_path) == path_key(source_path))
    }

    /// Folders of the target folder itself, from the top down.
    pub(crate) fn folders_above(&self) -> Vec<String> {
        let mut above = Vec::new();
        let mut parent = self.map_path("/x");
        loop {
            parent = parent_path(&parent).to_owned();
            if parent == "/" {
                break;
            }
            above.push(parent.clone());
        }
        above.reverse();
        above
    }

    /// A copied subscription runs only when that was asked for and it runs at
    /// the source.
    pub(crate) fn turns_on(&self, subscription: &Subscription) -> bool {
        self.enable_subscriptions && subscription.active
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceVersion {
    Newer,
    /// The earlier run did not say which version it took.
    Unknown,
}

impl SourceVersion {
    pub(crate) fn note(self, taken: bool) -> Text {
        match (self, taken) {
            (Self::Unknown, _) => say!(
                "plan.source_version_unknown",
                "the earlier run did not note which version of it it took, so the current one may be newer than what other servers got. A new plan copies the current version"
            ),
            (Self::Newer, false) => say!(
                "plan.source_changed_since_run",
                "it changed at the source since the earlier run, so finishing it now would mix two versions. It stays as it is; make a new plan to copy the current version"
            ),
            (Self::Newer, true) => say!(
                "plan.current_source",
                "it changed at the source since the earlier run, and this is the current version. Items that run finished keep the version it took"
            ),
        }
    }
}

/// Which data source a mapping is for, by its path at the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceKey {
    /// A shared data source, or the report an embedded one is in.
    pub path: String,
    /// Name of an embedded data source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl SourceKey {
    pub fn shared(path: &str) -> Self {
        Self {
            path: path.to_owned(),
            name: None,
        }
    }

    pub fn embedded(report: &str, name: &str) -> Self {
        Self {
            path: report.to_owned(),
            name: Some(name.to_owned()),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        path_key(&self.path) == path_key(&other.path)
            && self.name.as_deref().map(str::to_lowercase)
                == other.name.as_deref().map(str::to_lowercase)
    }
}

impl std::fmt::Display for SourceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.name {
            Some(name) => write!(f, "{}#{name}", self.path),
            None => f.write_str(&self.path),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceMapping {
    pub key: SourceKey,
    pub connect_string: Option<String>,
    pub login: Option<Login>,
}

/// How data sources change on their way to one target.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TargetMapping {
    pub sources: Vec<SourceMapping>,
    /// `(from, to)` database server names, applied to every connection string
    /// that has no mapping of its own.
    pub servers: Vec<(String, String)>,
}

impl TargetMapping {
    fn find(&self, key: &SourceKey) -> Option<&SourceMapping> {
        self.sources.iter().find(|m| m.key.matches(key))
    }

    pub fn login(&self, key: &SourceKey) -> Option<&Login> {
        self.find(key).and_then(|m| m.login.as_ref())
    }

    pub fn password(&self, key: &SourceKey) -> Option<&Secret> {
        self.login(key).map(|l| &l.password)
    }

    fn apply(&self, key: &SourceKey, definition: &mut DataSourceDefinition) {
        let mapping = self.find(key);
        let connect = mapping.and_then(|m| m.connect_string.clone()).or_else(|| {
            self.servers
                .iter()
                .find_map(|(from, to)| rdl::replace_server(&definition.connect_string, from, to))
        });
        if let Some(connect) = connect
            && connect != definition.connect_string
        {
            // A server that was only renamed leaves the password as gone as it was.
            definition.password_removed &= mapping.is_none_or(|m| m.connect_string.is_none());
            definition.connect_string = connect;
            definition.use_original_connect_string = false;
        }
        if let Some(login) = mapping.and_then(|m| m.login.as_ref()) {
            definition.credentials = CredentialRetrieval::Store;
            definition.user_name = Some(login.user_name.clone());
            definition.windows_credentials = login.windows;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Action {
    Create,
    Update,
    Unchanged,
    /// Differs, and the policy keeps what is there.
    Skip,
    /// Cannot be written as things are.
    Conflict,
}

impl Action {
    pub fn writes(self) -> bool {
        matches!(self, Self::Create | Self::Update)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedItem {
    pub source_path: String,
    pub path: String,
    pub kind: ItemKind,
    pub action: Action,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub differences: Vec<Difference>,
    /// Why it is a conflict, or what to know before writing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<Text>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source_digest: String,
    /// See [`RetryItem::writing`].
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub writing: String,
    /// What was on the target when the plan was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_digest: Option<String>,
    /// Typed passwords on the target, comparable in this process only.
    #[serde(skip)]
    pub target_passwords: Option<String>,
    /// Subscriptions that were on the target before the first run.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subscriptions_before: Vec<String>,
}

impl PlannedItem {
    fn new(source_path: &str, path: String, kind: ItemKind, action: Action) -> Self {
        Self {
            source_path: source_path.to_owned(),
            path,
            kind,
            action,
            differences: Vec::new(),
            notes: Vec::new(),
            source_digest: String::new(),
            writing: String::new(),
            target_digest: None,
            target_passwords: None,
            subscriptions_before: Vec::new(),
        }
    }

    /// An earlier run wrote the definition, and only the rest is to be done.
    /// Writing it again could cost a login somebody has entered since.
    pub(crate) fn only_settings(&self, options: &TransferOptions) -> bool {
        let first_step = |d: &Difference| {
            matches!(
                d,
                Difference::Definition
                    | Difference::Description
                    | Difference::Visibility
                    | Difference::Connection
                    | Difference::Link
            )
        };
        self.action == Action::Update
            && options.begun(&self.path).is_some()
            && !self.differences.iter().any(first_step)
    }

    /// Whether the target still has what the plan was made for.
    pub(crate) fn still_there(&self, now: &ItemState) -> bool {
        self.target_digest.as_ref() == Some(&now.digest())
            && self
                .target_passwords
                .as_ref()
                .is_none_or(|p| *p == now.password_mark())
    }
}

/// A stored login nobody can read back from the source server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingLogin {
    pub key: SourceKey,
    /// Where it has to be entered on the target.
    pub target_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_name: Option<String>,
    /// The password was typed into the connection string, not stored beside it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub in_connection_string: bool,
}

impl MissingLogin {
    /// What is not known about one data source.
    fn of(
        key: &SourceKey,
        target_path: &str,
        definition: &DataSourceDefinition,
        has_login: bool,
    ) -> Vec<Self> {
        let missing = |in_connection_string: bool| Self {
            key: key.clone(),
            target_path: target_path.to_owned(),
            user_name: definition
                .user_name
                .clone()
                .filter(|_| !in_connection_string),
            in_connection_string,
        };
        let stored = (definition.needs_password() && !has_login).then(|| missing(false));
        let typed = definition.password_removed.then(|| missing(true));
        stored.into_iter().chain(typed).collect()
    }

    /// What a folder of plain files leaves out of one item.
    pub(crate) fn in_files(path: &str, state: &ItemState) -> Vec<Self> {
        let embedded = state.settings.data_sources.iter();
        state
            .source
            .iter()
            .map(|d| (SourceKey::shared(path), d))
            .chain(embedded.filter_map(|s| match &s.binding {
                DataSourceBinding::Embedded { definition } => {
                    Some((SourceKey::embedded(path, &s.name), definition))
                }
                _ => None,
            }))
            .flat_map(|(key, d)| Self::of(&key, path, &d.clone().without_password(), false))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Plan {
    pub target: String,
    pub server: ServerInfo,
    /// In the order they are written.
    pub items: Vec<PlannedItem>,
    /// Shared schedules that will be created for subscriptions.
    pub schedules: Vec<String>,
    pub missing_logins: Vec<MissingLogin>,
    /// What this transfer leaves behind, in plain words.
    pub not_carried: Vec<Text>,
}

impl Plan {
    pub fn count(&self, action: Action) -> usize {
        self.items.iter().filter(|i| i.action == action).count()
    }

    pub fn has_writes(&self) -> bool {
        self.items.iter().any(|i| i.action.writes())
    }
}

/// The source, read once and shared by every target's plan.
pub(crate) struct Prepared {
    pub items: Vec<CatalogItem>,
    pub names: NameIndex,
}

/// Picks the items to take, adds what they need and the folders above them.
pub(crate) async fn prepare(
    source: &dyn Library,
    options: &TransferOptions,
    cancel: &CancellationToken,
) -> Result<Prepared> {
    let all = source.list().await?;
    if let Some(list) = &options.retry {
        let mut items: Vec<CatalogItem> = all
            .iter()
            .filter(|i| {
                list.iter().any(|r| {
                    path_key(&r.source_path) == path_key(&i.path)
                        && r.kind.is_none_or(|kind| kind == i.kind)
                })
            })
            .cloned()
            .collect();
        items.sort_by_key(|i| (i.kind, path_key(&i.path)));
        let names = NameIndex::new(&all);
        return Ok(Prepared { items, names });
    }
    for wanted in &options.scope {
        if wanted != "/"
            && !all
                .iter()
                .any(|i| in_scope(&i.path, std::slice::from_ref(wanted)))
        {
            return Err(match source.portal_items().await {
                PortalItems::Unread(why) => SsrsError::Unsupported(why),
                _ => SsrsError::NotFound {
                    path: wanted.clone(),
                },
            });
        }
    }
    let names = NameIndex::new(&all);
    let by_key: BTreeMap<String, &CatalogItem> =
        all.iter().map(|i| (path_key(&i.path), i)).collect();
    let mut chosen: BTreeSet<String> = all
        .iter()
        .filter(|i| in_scope(&i.path, &options.scope))
        .map(|i| path_key(&i.path))
        .collect();
    if options.dependencies && !options.scope.is_empty() {
        let mut queue: Vec<String> = chosen.iter().cloned().collect();
        while let Some(key) = queue.pop() {
            if cancel.is_cancelled() {
                return Err(SsrsError::Cancelled);
            }
            let Some(item) = by_key.get(&key) else {
                continue;
            };
            for needed in needs(source, item, &names).await? {
                let key = path_key(&needed);
                if by_key.contains_key(&key) && chosen.insert(key.clone()) {
                    queue.push(key);
                }
            }
        }
    }
    let mut folders = BTreeSet::new();
    for key in &chosen {
        let mut parent = parent_path(key).to_owned();
        while parent != "/" && folders.insert(parent.clone()) {
            parent = parent_path(&parent).to_owned();
        }
    }
    chosen.extend(folders.into_iter().filter(|f| by_key.contains_key(f)));
    let mut items: Vec<CatalogItem> = chosen
        .iter()
        .filter_map(|k| by_key.get(k).map(|i| (*i).clone()))
        .collect();
    // Dependency order: by kind, and folders from the top down.
    items.sort_by_key(|i| (i.kind, path_key(&i.path)));
    Ok(Prepared { items, names })
}

async fn needs(source: &dyn Library, item: &CatalogItem, names: &NameIndex) -> Result<Vec<String>> {
    if !matches!(
        item.kind,
        ItemKind::Report | ItemKind::DataSet | ItemKind::LinkedReport
    ) {
        return Ok(Vec::new());
    }
    let state = match wanted_state(source, item, names, Wanted::default()).await {
        Ok(state) => state,
        Err(e) if e.is_fatal_for_server() => return Err(e),
        // Shows up as this item's own problem in the plan.
        Err(_) => return Ok(Vec::new()),
    };
    let mut out: Vec<String> = state
        .settings
        .data_sources
        .iter()
        .filter_map(|s| match &s.binding {
            DataSourceBinding::Shared { path } => Some(path.clone()),
            _ => None,
        })
        .chain(
            state
                .settings
                .datasets
                .iter()
                .filter_map(|d| d.path.clone()),
        )
        .chain(state.settings.link.clone())
        .collect();
    if item.kind == ItemKind::Report
        && let Some(report) = state
            .content
            .as_ref()
            .and_then(|c| rdl::parse_report(c).ok())
    {
        out.extend(
            report
                .subreports
                .iter()
                .chain(&report.drillthrough)
                .filter_map(|r| names.find(r, &item.path, ItemKind::Report)),
        );
    }
    Ok(out)
}

/// Reads an item and fills in references a plain folder of files only has
/// inside the definitions.
pub(crate) async fn wanted_state(
    source: &dyn Library,
    item: &CatalogItem,
    names: &NameIndex,
    wanted: Wanted,
) -> Result<ItemState> {
    let mut state = read_state(source, item, wanted).await?;
    let Some(content) = &state.content else {
        return Ok(state);
    };
    let bind = |reference: &str| match names.find(reference, &item.path, ItemKind::DataSource) {
        Some(path) => DataSourceBinding::Shared { path },
        None => DataSourceBinding::Broken,
    };
    if item.kind == ItemKind::Report {
        let report = rdl::parse_report(content)?;
        if state.settings.data_sources.is_empty() {
            state.settings.data_sources = report
                .data_sources
                .iter()
                .filter_map(|s| {
                    Some(ItemDataSource {
                        name: s.name.clone(),
                        binding: bind(s.reference.as_deref()?),
                    })
                })
                .collect();
        }
        if state.settings.datasets.is_empty() {
            state.settings.datasets = report
                .datasets
                .iter()
                .filter_map(|d| {
                    let reference = d.shared_reference.as_deref()?;
                    Some(DataSetReference {
                        name: d.name.clone(),
                        path: names.find(reference, &item.path, ItemKind::DataSet),
                    })
                })
                .collect();
        }
    } else if item.kind == ItemKind::DataSet && state.settings.data_sources.is_empty() {
        let dataset = rdl::parse_shared_dataset(content)?;
        if let Some(reference) = dataset.data_source {
            state.settings.data_sources = vec![ItemDataSource {
                // The one name the server gives a shared dataset's source.
                name: "DataSetDataSource".into(),
                binding: bind(&reference),
            }];
        }
    }
    Ok(state)
}

/// The item as it should be on the target, with notes on what cannot be.
pub(crate) struct Desired {
    pub item: CatalogItem,
    pub state: ItemState,
    pub source_digest: String,
    pub logins: Vec<(String, Login)>,
    pub missing_logins: Vec<MissingLogin>,
}

pub(crate) async fn desired(
    source: &dyn Library,
    prepared_names: &NameIndex,
    item: &CatalogItem,
    options: &TransferOptions,
    mapping: &TargetMapping,
) -> Result<Desired> {
    let mut state = wanted_state(source, item, prepared_names, options.wanted()).await?;
    let source_digest = state.source_digest();
    let target_path = options.map_path(&item.path);
    let mut logins = Vec::new();
    let mut missing = Vec::new();
    if let Some(definition) = &mut state.source {
        let key = SourceKey::shared(&item.path);
        mapping.apply(&key, definition);
        let has_login = mapping.login(&key).is_some();
        missing.extend(MissingLogin::of(&key, &target_path, definition, has_login));
    }
    for source in &mut state.settings.data_sources {
        match &mut source.binding {
            DataSourceBinding::Shared { path } => *path = options.map_path(path),
            DataSourceBinding::Embedded { definition } => {
                let key = SourceKey::embedded(&item.path, &source.name);
                mapping.apply(&key, definition);
                let login = mapping.login(&key);
                missing.extend(MissingLogin::of(
                    &key,
                    &target_path,
                    definition,
                    login.is_some(),
                ));
                logins.extend(login.map(|l| (source.name.clone(), l.clone())));
            }
            DataSourceBinding::Broken => {}
        }
    }
    for dataset in &mut state.settings.datasets {
        dataset.path = dataset.path.as_deref().map(|p| options.map_path(p));
    }
    state.settings.link = state.settings.link.as_deref().map(|p| options.map_path(p));
    for subscription in state.settings.subscriptions.iter_mut().flatten() {
        subscription.report.clone_from(&target_path);
    }
    if !options.parameters {
        state.settings.parameters.clear();
    }
    Ok(Desired {
        item: CatalogItem {
            path: target_path,
            id: String::new(),
            mime_type: (item.kind == ItemKind::Resource).then(|| {
                state
                    .settings
                    .mime_type
                    .clone()
                    .unwrap_or_else(|| guess_mime(item.name()).to_owned())
            }),
            ..item.clone()
        },
        state,
        source_digest,
        logins,
        missing_logins: missing,
    })
}

/// The data sources of a report as they can really be set on the target.
pub(crate) struct Fit {
    pub sources: Vec<ItemDataSource>,
    /// Left as they are, because their stored password would be lost.
    pub kept: Vec<ItemDataSource>,
    /// Why some do not become what was wanted.
    pub problems: Vec<Text>,
}

/// Puts back what an export left out where the target still has it, and never
/// puts something without its password over something that works.
pub(crate) fn fit_sources(desired: &Desired, there: Option<&ItemState>) -> Fit {
    let mut fit = Fit {
        sources: Vec::new(),
        kept: Vec::new(),
        problems: Vec::new(),
    };
    for source in &desired.state.settings.data_sources {
        let current = there.and_then(|s| {
            s.settings
                .data_sources
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(&source.name))
        });
        let (definition, current) = match (&source.binding, current) {
            (DataSourceBinding::Broken, _) => continue,
            // One that is broken there has nothing to lose.
            (DataSourceBinding::Embedded { definition }, Some(current))
                if current.binding != DataSourceBinding::Broken =>
            {
                (definition, current)
            }
            _ => {
                fit.sources.push(source.clone());
                continue;
            }
        };
        let own = match &current.binding {
            DataSourceBinding::Embedded { definition } => Some(definition),
            _ => None,
        };
        let has_login = desired.logins.iter().any(|(name, _)| *name == source.name);
        let filled = match own {
            Some(own) => fill(definition, own),
            None => (!definition.password_removed).then(|| definition.clone()),
        };
        let problem = match filled {
            None => Some(say!(
                "plan.source_lost_password",
                "data source {name} keeps the connection it has, because the new one has lost its password. Enter a connection for this server",
                name = source.name.as_str()
            )),
            Some(filled) if !filled.needs_password() || has_login => {
                fit.sources.push(ItemDataSource {
                    name: source.name.clone(),
                    binding: DataSourceBinding::Embedded { definition: filled },
                });
                continue;
            }
            Some(_) => (!same_binding(&source.binding, &current.binding)).then(|| {
                say!(
                    "plan.source_needs_login",
                    "data source {name} keeps the connection it has, because the new one needs a login. Enter it for this server",
                    name = source.name.as_str()
                )
            }),
        };
        fit.problems.extend(problem);
        if own.is_some_and(DataSourceDefinition::needs_password) {
            fit.kept.push(current.clone());
        } else {
            fit.sources.push(current.clone());
        }
    }
    fit
}

/// `wanted` with the password it lost, taken from `there` when the rest of the
/// connection string is the same. `None` when it cannot be known.
pub(crate) fn fill(
    wanted: &DataSourceDefinition,
    there: &DataSourceDefinition,
) -> Option<DataSourceDefinition> {
    // A prompt means nothing for the other ways to sign in, so it is not a
    // difference, and what is there stays.
    let mut wanted = wanted.clone();
    if wanted.credentials != CredentialRetrieval::Prompt {
        wanted.prompt.clone_from(&there.prompt);
    }
    if !wanted.password_removed {
        return Some(wanted);
    }
    let same =
        there.clone().without_password().connect_string.trim() == wanted.connect_string.trim();
    same.then(|| DataSourceDefinition {
        connect_string: there.connect_string.clone(),
        password_removed: false,
        ..wanted
    })
}

pub(crate) fn subscription_name(subscription: &Subscription) -> Text {
    match subscription.description.as_deref() {
        Some(name) => say!(
            "results.subscription",
            "subscription \"{name}\"",
            name = name
        ),
        None => say!(
            "results.subscription_unnamed",
            "a subscription without a name"
        ),
    }
}

/// For loose files: the server wants a type with every resource.
fn guess_mime(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "svg" => "image/svg+xml",
        "css" => "text/css",
        "htm" | "html" => "text/html",
        "txt" => "text/plain",
        "xml" => "text/xml",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

/// Plans one target. Reads both sides, writes nothing.
pub async fn plan(
    source: &dyn Library,
    target: &dyn ReportServer,
    options: &TransferOptions,
    mapping: &TargetMapping,
    cancel: &CancellationToken,
    progress: &(dyn Fn(usize, usize) + Send + Sync),
) -> Result<Plan> {
    let root = options.target_folder.trim();
    if !matches!(root, "" | "/") {
        crate::paths::check_item_path(&format!("/{}", root.trim_matches('/')))?;
    }
    let prepared = prepare(source, options, cancel).await?;
    let server = target.info().await?;
    let there: BTreeMap<String, CatalogItem> = target
        .list()
        .await?
        .into_iter()
        .map(|i| (path_key(&i.path), i))
        .collect();

    // Paths that will exist once this plan has run.
    let coming: BTreeSet<String> = prepared
        .items
        .iter()
        .filter(|i| i.kind.can_transfer())
        .map(|i| path_key(&options.map_path(&i.path)))
        .collect();

    let mut plan = Plan {
        target: target.label(),
        server,
        ..Plan::default()
    };
    for path in options.folders_above() {
        let existing = there.get(&path_key(&path));
        let covered = options.covers("", &path);
        let mut item = PlannedItem::new("", path, ItemKind::Folder, Action::Unchanged);
        match existing {
            None if covered => item.action = Action::Create,
            None => {
                item.action = Action::Conflict;
                item.notes.push(say!(
                    "errors.gone",
                    "it was removed since the plan was made"
                ));
            }
            Some(i) if i.kind == ItemKind::Folder => {}
            Some(i) => {
                item.action = Action::Conflict;
                item.notes.push(say!(
                    "plan.other_kind",
                    "something else with this name is already there: {kind}",
                    kind = i.kind
                ));
            }
        }
        plan.items.push(item);
    }
    for listed in options.retry.iter().flatten() {
        let gone = !listed.source_path.is_empty()
            && !prepared
                .items
                .iter()
                .any(|i| path_key(&i.path) == path_key(&listed.source_path));
        if gone {
            let kind = listed.kind.unwrap_or_default();
            let mut item = PlannedItem::new(
                &listed.source_path,
                listed.path.clone(),
                kind,
                Action::Conflict,
            );
            item.notes.push(say!(
                "plan.source_gone",
                "it is no longer at the source, so it stays as it is"
            ));
            plan.items.push(item);
        }
    }

    let total = prepared.items.len();
    progress(0, total);
    let context = Context {
        source,
        target,
        options,
        mapping,
        names: &prepared.names,
        there: &there,
        coming: &coming,
        portal: target.portal_items().await,
    };
    let mut schedules = BTreeSet::new();
    let mut data_driven = 0;
    let mut stream = futures::stream::iter(&prepared.items)
        .map(|item| plan_item(&context, item))
        .buffered(PARALLEL_READS);
    let mut done = 0;
    while let Some(planned) = stream.next().await {
        if cancel.is_cancelled() {
            return Err(SsrsError::Cancelled);
        }
        let planned = planned?;
        if planned.item.action.writes() {
            plan.missing_logins.extend(planned.missing_logins);
            schedules.extend(planned.schedules);
            data_driven += planned.data_driven;
        }
        plan.items.push(planned.item);
        done += 1;
        progress(done, total);
    }
    drop(stream);

    if !schedules.is_empty() {
        let existing = target.schedules().await?;
        plan.schedules = schedules
            .into_iter()
            .filter(|name| !existing.iter().any(|s| same_name(&s.name, name)))
            .collect();
        let mut seen = BTreeSet::new();
        plan.schedules
            .retain(|name| seen.insert(name.to_lowercase()));
    }
    plan.not_carried = not_carried(&plan, options, &prepared.items, data_driven);
    Ok(plan)
}

struct Context<'a> {
    source: &'a dyn Library,
    target: &'a dyn ReportServer,
    options: &'a TransferOptions,
    mapping: &'a TargetMapping,
    names: &'a NameIndex,
    there: &'a BTreeMap<String, CatalogItem>,
    coming: &'a BTreeSet<String>,
    portal: PortalItems,
}

struct Planned {
    item: PlannedItem,
    missing_logins: Vec<MissingLogin>,
    schedules: Vec<String>,
    data_driven: usize,
}

async fn plan_item(context: &Context<'_>, item: &CatalogItem) -> Result<Planned> {
    let options = context.options;
    let path = options.map_path(&item.path);
    let mut planned = Planned {
        item: PlannedItem::new(&item.path, path.clone(), item.kind, Action::Conflict),
        missing_logins: Vec::new(),
        schedules: Vec::new(),
        data_driven: 0,
    };
    let existing = context.there.get(&path_key(&path));
    let refuse = |mut planned: Planned, why: Text| {
        planned.item.notes.push(why);
        Ok(planned)
    };
    if !item.kind.can_transfer() {
        return refuse(
            planned,
            say!(
                "plan.not_copied",
                "items of this kind cannot be copied: {kind}",
                kind = item.kind
            ),
        );
    }
    // Before any reason to leave the target alone: a retry has to know which
    // version this run would have taken.
    let desired = desired(
        context.source,
        context.names,
        item,
        options,
        context.mapping,
    )
    .await;
    match &desired {
        Ok(desired) => {
            planned
                .item
                .source_digest
                .clone_from(&desired.source_digest);
            planned.item.writing = desired.state.definition_digest();
        }
        Err(e) if e.is_fatal_for_server() => return Err(e.clone()),
        Err(_) => {}
    }
    if item.kind.is_rest_only() {
        match &context.portal {
            PortalItems::Listed => {}
            PortalItems::NoApi => {
                return refuse(
                    planned,
                    say!(
                        "plan.no_rest",
                        "the target has no REST API for this kind of item"
                    ),
                );
            }
            PortalItems::Unread(why) => return refuse(planned, why.clone()),
        }
    }
    if let Some(existing) = existing
        && existing.kind != item.kind
    {
        return refuse(
            planned,
            say!(
                "plan.other_kind",
                "something else with this name is already there: {kind}",
                kind = existing.kind
            ),
        );
    }
    let desired = match desired {
        Ok(desired) => desired,
        Err(e) => {
            return refuse(
                planned,
                say!(
                    "plan.source_unreadable",
                    "cannot be read: {detail}",
                    detail = e
                ),
            );
        }
    };
    for missing in broken_references(&desired.state, context) {
        planned.item.notes.push(missing);
    }
    planned.missing_logins.clone_from(&desired.missing_logins);
    let mut idle = Vec::new();
    for subscription in desired.state.settings.subscriptions.iter().flatten() {
        if subscription.data_driven {
            planned.data_driven += 1;
        } else {
            planned
                .schedules
                .extend(subscription.shared_schedule.clone());
            if !subscription.active {
                idle.push(say!(
                    "plan.subscription_off",
                    "{what} does not run at the source, so the copy is off too",
                    what = subscription_name(subscription)
                ));
            }
        }
    }
    let changed = options.source_changed(&path, &desired.source_digest);
    let stale = changed.filter(|_| !options.current_source);
    let Some(existing) = existing else {
        if let Some(stale) = stale {
            return refuse(planned, stale.note(false));
        }
        planned.item.action = Action::Create;
        planned.item.notes.extend(idle);
        planned.item.notes.extend(changed.map(|c| c.note(true)));
        return Ok(planned);
    };
    if item.kind == ItemKind::Folder && !options.security {
        planned.item.action = Action::Unchanged;
        return Ok(planned);
    }
    let there = match read_state(context.target, existing, options.wanted()).await {
        Ok(there) => there,
        Err(e) if e.is_fatal_for_server() => return Err(e),
        Err(e) => {
            return refuse(
                planned,
                say!(
                    "plan.target_unreadable",
                    "the one on the target cannot be read: {detail}",
                    detail = e
                ),
            );
        }
    };
    let mut found = differences(&desired.state, &there, item.kind);
    if item.kind == ItemKind::Folder {
        found.retain(|d| *d == Difference::Security);
    }
    let digest = there.digest();
    let on_target = there.settings.subscriptions.as_deref().unwrap_or_default();
    let mark = options.begun(&path);
    planned.item.subscriptions_before = match mark {
        Some(mark) => mark.subscriptions_before.clone(),
        None => on_target.iter().map(|s| s.id.clone()).collect(),
    };
    let left_on = mark.map(|m| still_on(m, on_target)).unwrap_or_default();
    // Nobody can read back whether a login arrived.
    let unfinished = mark.is_some_and(|m| !m.set_up);
    planned.item.action = match mark {
        _ if stale.is_some() => {
            planned.item.notes.extend(stale.map(|s| s.note(false)));
            planned.item.notes.extend(left_on.iter().map(left_on_note));
            Action::Conflict
        }
        None => ordinary(options, item.kind, &found),
        Some(mark) if item.kind == ItemKind::Folder => {
            // A folder that still inherits is as creating it leaves it. One
            // with permissions of its own got them from somebody.
            let inherits = there.settings.policies.as_ref().is_none_or(|p| p.inherited);
            if found.is_empty() {
                Action::Unchanged
            } else if mark.reached == Reached::Written
                || inherits
                || options.may_overwrite(item.kind)
            {
                Action::Update
            } else {
                planned.item.notes.push(say!(
                    "plan.folder_permissions",
                    "it does not have the permissions the folder has at the source. The earlier run did not get to set them, and somebody has set others. Check who can open it; make a new plan to replace them"
                ));
                Action::Conflict
            }
        }
        Some(mark) => {
            let written = !found.iter().any(|d| {
                matches!(
                    d,
                    Difference::Definition | Difference::Connection | Difference::Link
                )
            });
            // The definition differs, and still it is the one that run sent.
            let ours = mark.writing.as_ref() == Some(&there.definition_digest());
            if written || ours {
                if !left_on.is_empty() && !found.contains(&Difference::Subscriptions) {
                    found.push(Difference::Subscriptions);
                }
                let unsure = not_ours_for_sure(options, mark, &desired.state, on_target);
                planned
                    .item
                    .notes
                    .extend(unsure.iter().copied().map(unsure_note));
                if unfinished || !found.is_empty() {
                    if matches!(
                        item.kind,
                        ItemKind::Report | ItemKind::LinkedReport | ItemKind::DataSet
                    ) {
                        planned.item.notes.push(say!(
                            "plan.set_again",
                            "finishing it sets its data sources, its parameters and, if you copy them, its permissions again, also where somebody changed them by hand since"
                        ));
                    }
                    Action::Update
                } else if unsure.is_empty() {
                    Action::Unchanged
                } else {
                    Action::Conflict
                }
            } else if mark.before.as_ref() == Some(&digest) {
                // The earlier run did not get to it after all.
                Action::Update
            } else {
                planned.item.notes.push(say!(
                    "plan.changed_since_run",
                    "what is on the target is not what the earlier run was writing. Somebody may have changed it, or this server keeps it in another form. It stays as it is; make a new plan to replace it"
                ));
                planned.item.notes.extend(left_on.iter().map(left_on_note));
                Action::Conflict
            }
        }
    };
    if planned.item.action.writes() {
        planned.item.notes.extend(changed.map(|c| c.note(true)));
    }
    planned.item.target_digest = Some(digest);
    planned.item.target_passwords = Some(there.password_mark());
    planned.item.differences = found;
    if planned.item.action == Action::Update {
        planned.item.notes.extend(idle);
        planned
            .item
            .notes
            .extend(fit_sources(&desired, Some(&there)).problems);
        // Data sources that are there already keep what they have, unless an
        // earlier run was in the middle of setting them.
        planned.missing_logins.retain(|m| match &m.key.name {
            Some(name) => {
                unfinished
                    || !there
                        .settings
                        .data_sources
                        .iter()
                        .any(|s| s.name.eq_ignore_ascii_case(name))
            }
            None => !m.in_connection_string,
        });
        if let (Some(wanted), Some(has)) = (&desired.state.source, &there.source) {
            if fill(wanted, has).is_none() {
                planned.item.action = Action::Conflict;
                planned.item.notes.push(say!(
                    "plan.shared_lost_password",
                    "it keeps the connection it has, because the new one has lost its password. Enter a connection for this server"
                ));
            } else if has.needs_password()
                && !planned.missing_logins.is_empty()
                && !planned.item.only_settings(options)
            {
                planned.item.notes.push(say!(
                    "plan.login_overwritten",
                    "replacing it removes the password stored on this server"
                ));
            }
        }
    }
    Ok(planned)
}

fn ordinary(options: &TransferOptions, kind: ItemKind, found: &[Difference]) -> Action {
    if found.is_empty() {
        Action::Unchanged
    } else if options.may_overwrite(kind) {
        Action::Update
    } else {
        Action::Skip
    }
}

/// Subscriptions the earlier run created, could not turn off, and that run.
pub(crate) fn still_on<'a>(mark: &RetryItem, there: &'a [Subscription]) -> Vec<&'a Subscription> {
    there
        .iter()
        .filter(|t| t.active && mark.subscriptions.iter().any(|s| s.left_on && s.id == t.id))
        .collect()
}

/// Running subscriptions like one this copy keeps off. The earlier run may have
/// made them without getting their id, and so may anybody else.
pub(crate) fn not_ours_for_sure<'a>(
    options: &TransferOptions,
    mark: &RetryItem,
    wanted: &ItemState,
    there: &'a [Subscription],
) -> Vec<&'a Subscription> {
    let off = |t: &Subscription| {
        let wanted = wanted.settings.subscriptions.iter().flatten();
        wanted
            .filter(|s| !s.data_driven && !options.turns_on(s))
            .any(|s| same_subscription(s, t))
    };
    there
        .iter()
        .filter(|t| {
            t.active
                && !mark.subscriptions.iter().any(|s| s.id == t.id)
                && !mark.subscriptions_before.contains(&t.id)
                && off(t)
        })
        .collect()
}

fn left_on_note(subscription: &&Subscription) -> Text {
    say!(
        "plan.subscription_left_on",
        "{what} was created by the earlier run, which could not turn it off. It still runs; turn it off on the server",
        what = subscription_name(subscription)
    )
}

pub(crate) fn unsure_note(subscription: &Subscription) -> Text {
    say!(
        "plan.subscription_unsure",
        "{what} runs on this server, and it is not known whether the earlier run created it. It stays on; turn it off on the server if it should not run",
        what = subscription_name(subscription)
    )
}

fn broken_references(state: &ItemState, context: &Context<'_>) -> Vec<Text> {
    let known = |path: &str| {
        let key = path_key(path);
        context.coming.contains(&key) || context.there.contains_key(&key)
    };
    let mut out = Vec::new();
    for source in &state.settings.data_sources {
        match &source.binding {
            DataSourceBinding::Shared { path } if !known(path) => out.push(say!(
                "plan.source_not_there",
                "data source {name} points at {path}, which is not on the target",
                name = source.name.as_str(),
                path = path.as_str()
            )),
            DataSourceBinding::Broken => out.push(say!(
                "plan.source_broken",
                "data source {name} is already broken at the source",
                name = source.name.as_str()
            )),
            _ => {}
        }
    }
    for dataset in &state.settings.datasets {
        match &dataset.path {
            Some(path) if !known(path) => out.push(say!(
                "plan.dataset_not_there",
                "dataset {name} points at {path}, which is not on the target",
                name = dataset.name.as_str(),
                path = path.as_str()
            )),
            None => out.push(say!(
                "plan.dataset_broken",
                "dataset {name} is already broken at the source",
                name = dataset.name.as_str()
            )),
            _ => {}
        }
    }
    if let Some(link) = state.settings.link.as_deref().filter(|l| !known(l)) {
        out.push(say!(
            "plan.link_not_there",
            "it links to {path}, which is not on the target",
            path = link
        ));
    }
    out
}

fn not_carried(
    plan: &Plan,
    options: &TransferOptions,
    items: &[CatalogItem],
    data_driven: usize,
) -> Vec<Text> {
    let mut out = Vec::new();
    if !plan.missing_logins.is_empty() {
        out.push(say!("not_carried.passwords", "Data source passwords ({count}). Report servers never give them back, so enter them again", count = plan.missing_logins.len()));
    }
    if !options.security {
        out.push(say!(
            "not_carried.security",
            "Item security, because it was not chosen. New items inherit from their folder"
        ));
    }
    if options.subscriptions {
        if data_driven > 0 {
            out.push(say!(
                "not_carried.data_driven",
                "Data-driven subscriptions ({count}). Create them again on the target",
                count = data_driven
            ));
        }
        out.push(say!(
            "not_carried.owners",
            "Subscription owners. The account doing the copy becomes the owner"
        ));
        out.push(say!(
            "not_carried.subscription_language",
            "The language of subscriptions. A report server does not say which one they have, so SQLly asks for US English, and the copies may use its formats. Check the dates in their parameters"
        ));
        out.push(say!(
            "not_carried.share_passwords",
            "Passwords inside file share subscriptions"
        ));
    } else {
        out.push(say!(
            "not_carried.subscriptions",
            "Subscriptions and shared schedules, because they were not chosen"
        ));
    }
    out.push(say!(
        "not_carried.history",
        "Report history, snapshots, cache settings, comments and My Reports settings"
    ));
    out.push(say!(
        "not_carried.server",
        "Server settings, system roles and encryption keys"
    ));
    if items.iter().any(|i| i.kind == ItemKind::PowerBiReport) {
        out.push(
            say!("not_carried.power_bi", "Data source logins, refresh plans and row-level roles of Power BI reports. Set them on the target"),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_folder_and_policy() {
        let options = TransferOptions {
            target_folder: "Test/".into(),
            policy: OverwritePolicy::Overwrite,
            ..TransferOptions::default()
        };
        assert_eq!(options.map_path("/Sales/Daily"), "/Test/Sales/Daily");
        assert_eq!(TransferOptions::default().map_path("/Sales"), "/Sales");
        assert!(options.may_overwrite(ItemKind::Report));
        assert!(
            !options.may_overwrite(ItemKind::DataSource),
            "kept unless asked"
        );
        assert!(!TransferOptions::default().may_overwrite(ItemKind::Report));
    }

    #[test]
    fn mappings_change_only_their_own_source() {
        let mapping = TargetMapping {
            sources: vec![SourceMapping {
                key: SourceKey::embedded("/R", "Own"),
                connect_string: None,
                login: Some(Login {
                    user_name: "svc".into(),
                    password: Secret::new("x"),
                    windows: true,
                }),
            }],
            servers: vec![("db1".into(), "db2".into())],
        };
        let mut definition = DataSourceDefinition {
            connect_string: "Data Source=db1".into(),
            use_original_connect_string: true,
            ..DataSourceDefinition::default()
        };
        mapping.apply(&SourceKey::embedded("/r", "own"), &mut definition);
        assert_eq!(definition.connect_string, "Data Source=db2");
        assert!(!definition.use_original_connect_string);
        assert!(definition.needs_password() && definition.windows_credentials);
        let mut other = DataSourceDefinition::default();
        mapping.apply(&SourceKey::shared("/R"), &mut other);
        assert_eq!(other, DataSourceDefinition::default());
    }
}
