//! The table lists of Settings ▸ AI ▸ MCP in SQLLY's own AI features: the
//! tools of the AI panel's agent mode and of notebooks, and the results that
//! a notebook already has. The rules and the check are those of the MCP
//! server ([`super::table_catalog`]).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlly_core::{ConnectionProfile, DatabaseType};
use uuid::Uuid;

use super::host::PolicySource;
use super::policy::McpPolicy;
use super::table_catalog::TableLists;
use super::table_policy::{Place, TableRules, UNREADABLE};
use crate::masking::identifiers;
use crate::notebook::CellKind;
use crate::notebook::cells::diff::{DiffCellSpec, SideSource};
use crate::notebook::cells::kpi::KpiCellSpec;
use crate::notebook::document::SourceLanguage;
use crate::notebook::fingerprint::ConnectionIdentity;
use crate::notebook::origin::Origin;
use crate::notebook::params::{ParamStyle, ParamType, ParameterDef, find_param_uses};
use crate::notebook::references::{RefTarget, find_references};
use crate::services::Services;

/// Connection, engine, database and text of a query that made a result.
type Asked<'a> = (Option<Uuid>, Option<DatabaseType>, Option<&'a str>, &'a str);

/// How a refusal starts, so that the app can say it in the user's language.
const REFUSED: &str = "refused by the table list in Settings > AI > MCP: ";

/// How long the results of one notebook may take to check. The rest is held
/// back, and goes on from there the next time.
const RESULTS_TIME: Duration = Duration::from_secs(20);

/// Whether a tool said no because of the table lists.
pub fn is_refusal(text: &str) -> bool {
    text.starts_with(REFUSED)
}

/// Whether it did because the lists cannot be read.
pub fn is_unreadable(text: &str) -> bool {
    text.strip_prefix(REFUSED)
        .is_some_and(|why| why.starts_with(UNREADABLE))
}

/// The refusal in words that fit the app: it is no MCP server, and its tools
/// are fewer.
fn in_the_app(why: String) -> String {
    let why = why.strip_prefix("refused: ").unwrap_or(&why);
    let why = why
        .replace("the MCP table policy", "the table list")
        .replace(
            "list_tables or describe_table",
            "list_tables or get_columns",
        )
        .replace("Use describe_table", "Use get_columns");
    format!("{REFUSED}{why}")
}

fn rules_of(
    policy: &McpPolicy,
    id: Uuid,
    engine: DatabaseType,
    database: Option<&str>,
) -> TableRules {
    TableRules {
        policy: policy.effective_table_policy(id),
        place: Place::of(engine, database),
    }
}

/// The lists for one of the app's own AI features. They are read again for
/// each call, so a change counts at once.
#[derive(Clone)]
pub struct TableAccess {
    lists: Arc<TableLists>,
    policy: Arc<dyn PolicySource>,
}

/// Which tables of a list may be named to the model.
pub struct Shown(TableRules);

impl Shown {
    pub fn table(&self, schema: Option<&str>, name: &str) -> bool {
        self.0.allows_table(schema, name)
    }
}

impl TableAccess {
    /// `services` are those that reach the connection.
    pub fn new(services: &Services, policy: Arc<dyn PolicySource>) -> Self {
        Self {
            lists: Arc::new(TableLists::of_the_app(services)),
            policy,
        }
    }

    /// Without what other checks have learned of the servers.
    #[cfg(test)]
    pub(crate) fn alone(services: &Services, policy: Arc<dyn PolicySource>) -> Self {
        Self {
            lists: Arc::new(TableLists::new(services)),
            policy,
        }
    }

    fn rules(&self, profile: &ConnectionProfile) -> TableRules {
        let database = profile.database.as_deref();
        let policy = self.policy.load();
        rules_of(&policy, profile.id.0, profile.database_type, database)
    }

    /// An error if the lists cannot be read: an empty answer would look like
    /// an empty database.
    pub fn shown(&self, profile: &ConnectionProfile) -> Result<Shown, String> {
        let rules = self.rules(profile);
        rules.policy.readable().map_err(in_the_app)?;
        Ok(Shown(rules))
    }

    pub async fn check_table(
        &self,
        profile: &ConnectionProfile,
        table: &str,
    ) -> Result<(), String> {
        let rules = self.rules(profile);
        let checked = self.lists.check_table(&rules, profile, table).await;
        checked.map_err(in_the_app)
    }

    pub async fn check_sql(&self, profile: &ConnectionProfile, sql: &str) -> Result<(), String> {
        let rules = self.rules(profile);
        let checked = self.lists.check_sql(&rules, profile, sql).await;
        checked.map_err(in_the_app)
    }
}

/// Finds the notebook results that a model may not see, by what each was
/// made from.
pub struct ResultCheck {
    policy: McpPolicy,
    connections: BTreeMap<Uuid, (ConnectionProfile, TableAccess)>,
}

impl ResultCheck {
    /// `connection` gives a connection with the services that reach it.
    /// `None` when no list is set: every result may be shown then.
    pub fn new<'a>(
        policy: &Arc<dyn PolicySource>,
        origins: impl IntoIterator<Item = &'a Option<Arc<Origin>>>,
        connection: impl Fn(Uuid) -> Option<(ConnectionProfile, Services)>,
    ) -> Option<Self> {
        let rules = policy.load();
        if !rules.has_table_lists() {
            return None;
        }
        let mut left: Vec<&Origin> = origins.into_iter().flatten().map(Arc::as_ref).collect();
        let mut connections = BTreeMap::new();
        while let Some(origin) = left.pop() {
            left.extend(&origin.inputs);
            let Some(id) = origin.connection_id else {
                continue;
            };
            if !connections.contains_key(&id)
                && let Some((profile, services)) = connection(id)
            {
                let access = TableAccess::new(&services, policy.clone());
                connections.insert(id, (profile, access));
            }
        }
        Some(Self {
            policy: rules,
            connections,
        })
    }

    /// Without what other checks have learned of the servers.
    #[cfg(test)]
    pub(crate) fn alone(mut self, services: &Services) -> Self {
        for (_, access) in self.connections.values_mut() {
            *access = TableAccess::alone(services, access.policy.clone());
        }
        self
    }

    /// The keys of `results` that are held back: those that read a denied
    /// table, and those of which that is not clear.
    pub async fn held_back<K: Ord + Clone>(
        &self,
        results: &BTreeMap<K, Option<Arc<Origin>>>,
    ) -> BTreeSet<K> {
        let start = Instant::now();
        let mut known = HashMap::new();
        let mut held_back = BTreeSet::new();
        for (key, origin) in results {
            let fine = match origin {
                Some(origin) if start.elapsed() < RESULTS_TIME => {
                    self.allows(origin, &mut known).await
                }
                _ => false,
            };
            if !fine {
                held_back.insert(key.clone());
            }
        }
        held_back
    }

    /// Whether the lists allow all that `origin` was made from.
    async fn allows<'a>(&self, origin: &'a Origin, known: &mut HashMap<Asked<'a>, bool>) -> bool {
        let mut left = vec![origin];
        while let Some(origin) = left.pop() {
            if !origin.known || !reads_only_its_inputs(origin) {
                return false;
            }
            if origin.kind == CellKind::Sql {
                let database = database_of(origin);
                let text = origin.source.as_str();
                let key = (origin.connection_id, origin.engine, database, text);
                // The names in a text that reads other cells depend on those,
                // and whether DuckDB is the notebook's own on more than this.
                let is_all =
                    origin.inputs.is_empty() && origin.engine != Some(DatabaseType::DuckDb);
                let fine = match known.get(&key) {
                    Some(fine) if is_all => *fine,
                    _ => self.allows_sql(origin).await,
                };
                if is_all {
                    known.insert(key, fine);
                }
                if !fine {
                    return false;
                }
            }
            left.extend(&origin.inputs);
        }
        true
    }

    /// Whether a query ran on the notebook's own data. That is a DuckDB of
    /// its own, while the cell is set to some other connection, or to none.
    fn is_local(&self, origin: &Origin) -> bool {
        if origin.engine != Some(DatabaseType::DuckDb) {
            return false;
        }
        let id = origin.connection_id;
        let set_to = origin.identity.as_ref();
        let is_it = set_to.is_some_and(|own| id.is_some_and(|id| own.profile_id == id.to_string()));
        let connection = id.and_then(|id| self.connections.get(&id));
        match connection {
            Some((profile, _)) => profile.database_type != DatabaseType::DuckDb,
            None => {
                let duckdb = |own: &ConnectionIdentity| own.engine.to_lowercase().contains("duck");
                !is_it && (id.is_some() || !set_to.is_some_and(duckdb))
            }
        }
    }

    async fn allows_sql(&self, origin: &Origin) -> bool {
        let Some(engine) = origin.engine else {
            return false;
        };
        let database = database_of(origin).map(str::to_string);
        let connection = origin
            .connection_id
            .and_then(|id| self.connections.get(&id));
        if self.is_local(origin) {
            let id = origin.connection_id.unwrap_or_default();
            let rules = rules_of(&self.policy, id, engine, None);
            if rules.is_empty() {
                return true;
            }
            let Some((sql, mut own)) = plain_sql(origin, engine) else {
                return false;
            };
            for input in &origin.inputs {
                own.extend(input.name.clone());
                own.push(input.cell_id.clone());
            }
            return TableLists::check_local_sql(&rules, engine, &sql, &own).is_ok();
        }
        let Some((profile, access)) = connection else {
            // Of a connection that is gone, the views are not known. Without
            // any, it is not known whose list counts.
            let gone = origin.connection_id;
            return gone.is_some_and(|id| self.policy.effective_table_policy(id).is_empty());
        };
        let mut profile = profile.clone();
        profile.database = database.or(profile.database);
        let rules = rules_of(
            &self.policy,
            profile.id.0,
            engine,
            profile.database.as_deref(),
        );
        if rules.is_empty() {
            return true;
        }
        // The connection has been changed to another kind of server since.
        if profile.database_type != engine {
            return false;
        }
        let Some((sql, own)) = plain_sql(origin, engine) else {
            return false;
        };
        let checked = access.lists.check_sql_beside(&rules, &profile, &sql, &own);
        checked.await.is_ok()
    }
}

/// The database a query ran in, if that is known of the connection it ran on.
/// A comparison can run a cell's text on another one.
fn database_of(origin: &Origin) -> Option<&str> {
    let set_to = origin.identity.as_ref()?;
    let is_it = origin.connection_id?.to_string() == set_to.profile_id;
    set_to.database.as_deref().filter(|_| is_it)
}

/// Whether a cell takes all its data from the inputs that its origin lists.
fn reads_only_its_inputs(origin: &Origin) -> bool {
    let compares_with_now =
        |source: &SideSource| matches!(source, SideSource::Current | SideSource::Connection(_));
    match origin.kind {
        // An earlier result can come from an earlier text.
        CellKind::Diff => {
            let spec = DiffCellSpec::from_spec(&origin.spec);
            compares_with_now(&spec.left.source) && compares_with_now(&spec.right.source)
        }
        CellKind::Kpi => KpiCellSpec::parse(&origin.spec)
            .is_ok_and(|spec| !(spec.uses_baseline() && spec.baseline_is_previous_run())),
        CellKind::Assertion => origin.spec.get("baseline").is_none_or(|own| own.is_null()),
        CellKind::Sql
        | CellKind::Markdown
        | CellKind::Parameter
        | CellKind::Scalar
        | CellKind::Transform
        | CellKind::Chart
        | CellKind::Table
        | CellKind::Pivot
        | CellKind::Plan
        | CellKind::Profile
        | CellKind::Layout
        | CellKind::Attachment => true,
        // It reads the related tables itself.
        CellKind::EntityDetail => false,
        CellKind::Ai | CellKind::Export | CellKind::Python | CellKind::Unknown(_) => false,
    }
}

/// The SQL of a cell with a plain name for each `{{cell}}` and a number for
/// each parameter, and those names. `None` when a parameter stands for a
/// table or a column.
fn plain_sql(origin: &Origin, engine: DatabaseType) -> Option<(String, Vec<String>)> {
    let source = &origin.source;
    let is_value = |name: &str| {
        let mut values = origin.value_parameters.iter();
        values.any(|own| own.eq_ignore_ascii_case(name))
    };
    let mut names = Vec::new();
    let mut parts: Vec<(usize, usize, String)> = Vec::new();
    for reference in find_references(source, SourceLanguage::Sql, engine) {
        let word = match &reference.target {
            RefTarget::Cell(token) => {
                let is_it = |input: &&Origin| {
                    let name = input.name.as_deref().unwrap_or_default();
                    input.cell_id == *token || name.eq_ignore_ascii_case(token)
                };
                match origin.inputs.iter().find(is_it) {
                    Some(input) if input.kind == CellKind::Scalar => "0".to_string(),
                    Some(_) => {
                        let name = format!("sqlly_cell_{}", names.len());
                        names.push(name.clone());
                        name
                    }
                    None => return None,
                }
            }
            RefTarget::Param { name, .. } if is_value(name) => "0".to_string(),
            RefTarget::Param { .. } => return None,
        };
        parts.push((reference.start, reference.end, word));
    }
    // Any `:name` and `@name`, also of a parameter that is gone.
    let words = identifiers(source).into_iter();
    let words: Vec<_> = words
        .map(|name| name.trim_start_matches(['@', ':', '$']).to_string())
        .map(|name| ParameterDef::new(name, ParamType::String))
        .collect();
    let declared = source.to_ascii_lowercase().find("declare");
    for used in find_param_uses(engine, source, &words) {
        match used.style {
            ParamStyle::Template => continue,
            _ if is_value(&used.name) => parts.push((used.start, used.end, "0".into())),
            // A variable of the script itself.
            ParamStyle::At if declared.is_some_and(|at| at < used.start) => {}
            _ => return None,
        }
    }
    parts.sort_by_key(|part| part.0);
    let mut sql = String::with_capacity(source.len());
    let mut last = 0;
    for (start, end, word) in parts {
        sql.push_str(source.get(last..start)?);
        sql.push_str(&word);
        last = end;
    }
    sql.push_str(&source[last..]);
    Some((sql, names))
}
