//! One item with everything that is compared and carried.

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::library::{Library, Wanted};
use crate::model::{
    CatalogItem, CredentialRetrieval, DataSourceBinding, DataSourceDefinition, ItemKind,
    ItemSettings, NameValue, ParameterSetting, Subscription, path_key,
};
use crate::paths::sha256_hex;
use crate::say;
use crate::text::Text;

#[derive(Debug, Clone, Default)]
pub struct ItemState {
    pub description: Option<String>,
    pub hidden: bool,
    /// Definition file; `None` for folders, data sources and links.
    pub content: Option<Bytes>,
    pub source: Option<DataSourceDefinition>,
    pub settings: ItemSettings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Difference {
    Definition,
    Description,
    Visibility,
    Connection,
    DataSources,
    Datasets,
    Parameters,
    Link,
    Security,
    Subscriptions,
}

impl Difference {
    pub fn text(self) -> Text {
        match self {
            Self::Definition => say!("differences.definition", "definition"),
            Self::Description => say!("differences.description", "description"),
            Self::Visibility => say!("differences.visibility", "hidden or shown"),
            Self::Connection => say!("differences.connection", "connection"),
            Self::DataSources => say!("differences.data_sources", "data sources"),
            Self::Datasets => say!("differences.datasets", "shared datasets"),
            Self::Parameters => say!("differences.parameters", "parameter settings"),
            Self::Link => say!("differences.link", "linked report"),
            Self::Security => say!("differences.security", "security"),
            Self::Subscriptions => say!("differences.subscriptions", "subscriptions"),
        }
    }
}

pub async fn read_state(
    library: &dyn Library,
    item: &CatalogItem,
    wanted: Wanted,
) -> Result<ItemState> {
    let mut state = ItemState {
        description: item.description.clone().filter(|d| !d.is_empty()),
        hidden: item.hidden,
        ..ItemState::default()
    };
    match item.kind {
        ItemKind::Folder | ItemKind::LinkedReport => {}
        ItemKind::DataSource => state.source = Some(library.data_source(&item.path).await?),
        _ => state.content = Some(library.definition(item).await?),
    }
    state.settings = library.settings(item, wanted).await?;
    Ok(state)
}

impl ItemState {
    fn definitions(&self) -> impl Iterator<Item = &DataSourceDefinition> {
        let embedded = self.settings.data_sources.iter();
        self.source
            .iter()
            .chain(embedded.filter_map(|s| match &s.binding {
                DataSourceBinding::Embedded { definition } => Some(definition),
                _ => None,
            }))
    }

    /// Changes whenever something that would be overwritten changes, and is the
    /// same in every process. It is saved with results, so of a typed password
    /// it has only that there is one: a hash would help guess it.
    pub fn digest(&self) -> String {
        let typed: Vec<bool> = self
            .definitions()
            .map(DataSourceDefinition::has_typed_password)
            .collect();
        let stripped = self.stripped_content();
        let settings = serde_json::json!([
            self.description,
            self.hidden,
            self.source,
            self.settings.data_sources,
            self.settings.datasets,
            self.settings.parameters,
            self.settings.link,
            typed,
            stripped.is_some(),
        ]);
        let mut data = settings.to_string().into_bytes();
        match (&stripped, &self.content) {
            (Some(text), _) => data.extend_from_slice(sha256_hex(text.as_bytes()).as_bytes()),
            (None, Some(content)) => data.extend_from_slice(sha256_hex(content).as_bytes()),
            (None, None) => {}
        }
        sha256_hex(&data)
    }

    /// Only what the first write of an item sends. Servers give a definition
    /// back byte for byte, so what a run wrote can be told from anything else.
    pub(crate) fn definition_digest(&self) -> String {
        let source = self.source.as_ref().map(|d| {
            let plain = comparable(&d.clone().without_password());
            serde_json::json!(plain)
        });
        let link = self.settings.link.as_deref().map(path_key);
        let content = match self.stripped_content() {
            Some(text) => Some(sha256_hex(text.as_bytes())),
            None => self.content.as_deref().map(sha256_hex),
        };
        sha256_hex(
            serde_json::json!([source, link, content])
                .to_string()
                .as_bytes(),
        )
    }

    /// [`Self::digest`] with permissions and subscriptions, as far as they were
    /// read. Leaves out what changes by itself, such as when one last ran.
    pub(crate) fn source_digest(&self) -> String {
        let subscriptions: Option<Vec<_>> = self.settings.subscriptions.as_ref().map(|all| {
            all.iter()
                .map(|s| {
                    // The id of a shared schedule means nothing.
                    let own = s.shared_schedule.is_none().then_some(&s.match_data);
                    serde_json::json!([
                        s.description,
                        s.data_driven,
                        s.delivery_extension,
                        s.delivery_settings,
                        s.event_type,
                        s.shared_schedule,
                        own,
                        s.parameters,
                        s.active,
                    ])
                    .to_string()
                })
                .collect()
        });
        let subscriptions = subscriptions.map(|mut all| {
            all.sort();
            all
        });
        // An inherited list changes with its folder, not with the item.
        let policies = self.settings.policies.as_ref().map(|p| {
            let own = p.policies.iter().filter(|_| !p.inherited);
            let mut own: Vec<String> = own.map(|p| serde_json::json!(p).to_string()).collect();
            own.sort();
            (p.inherited, own)
        });
        let more = serde_json::json!([self.digest(), policies, subscriptions]);
        sha256_hex(more.to_string().as_bytes())
    }

    /// The definition without passwords, when some are typed into it.
    fn stripped_content(&self) -> Option<String> {
        let content = self.content.as_deref()?;
        crate::rdl::without_typed_passwords(content)
    }

    /// Changes with the typed passwords. Mixed with a value that lives as long
    /// as this process, and never saved.
    pub(crate) fn password_mark(&self) -> String {
        static SALT: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
        let mut data = SALT.get_or_init(rand::random).to_vec();
        for definition in self.definitions().filter(|d| d.has_typed_password()) {
            data.extend_from_slice(definition.connect_string.as_bytes());
            data.push(0);
        }
        if self.stripped_content().is_some() {
            data.extend_from_slice(self.content.as_deref().unwrap_or_default());
        }
        sha256_hex(&data)
    }
}

/// Whether two states look the same only because one side's connection string
/// lost its password.
pub fn password_not_compared(a: &ItemState, b: &ItemState) -> bool {
    let unknown = |s: &ItemState| s.definitions().any(|d| d.password_removed);
    unknown(a) || unknown(b)
}

/// What applying `wanted` would change on `there`. A setting `wanted` does not
/// mention is not a difference.
pub fn differences(wanted: &ItemState, there: &ItemState, kind: ItemKind) -> Vec<Difference> {
    let mut out = Vec::new();
    let mut add = |differs: bool, what| {
        if differs {
            out.push(what);
        }
    };
    if let (Some(a), Some(b)) = (&wanted.content, &there.content) {
        add(!same_content(a, b, kind), Difference::Definition);
    }
    add(
        wanted.description != there.description,
        Difference::Description,
    );
    add(wanted.hidden != there.hidden, Difference::Visibility);
    if let (Some(a), Some(b)) = (&wanted.source, &there.source) {
        add(!same_definition(a, b), Difference::Connection);
    }
    let (a, b) = (&wanted.settings, &there.settings);
    add(
        a.data_sources.iter().any(|s| {
            !b.data_sources.iter().any(|t| {
                t.name.eq_ignore_ascii_case(&s.name) && same_binding(&s.binding, &t.binding)
            })
        }),
        Difference::DataSources,
    );
    add(
        a.datasets.iter().any(|d| {
            d.path.is_some()
                && !b.datasets.iter().any(|t| {
                    t.name.eq_ignore_ascii_case(&d.name)
                        && t.path.as_deref().map(path_key) == d.path.as_deref().map(path_key)
                })
        }),
        Difference::Datasets,
    );
    add(
        a.parameters.iter().any(|p| {
            !b.parameters
                .iter()
                .any(|t| t.name == p.name && same_parameter(p, t))
        }),
        Difference::Parameters,
    );
    add(
        a.link.is_some() && a.link.as_deref().map(path_key) != b.link.as_deref().map(path_key),
        Difference::Link,
    );
    if let (Some(a), Some(b)) = (&a.policies, &b.policies) {
        // Two inherited lists differ only because their folders do.
        add(
            a.inherited != b.inherited || (!a.inherited && a.policies != b.policies),
            Difference::Security,
        );
    }
    if let (Some(a), Some(b)) = (&a.subscriptions, &b.subscriptions) {
        add(
            a.iter().any(|s| !b.iter().any(|t| same_subscription(s, t))),
            Difference::Subscriptions,
        );
    }
    out
}

/// Line ends, byte order marks, spacing between elements and the order of
/// attributes change without the report changing.
fn same_content(a: &[u8], b: &[u8], kind: ItemKind) -> bool {
    if a == b {
        return true;
    }
    let text = matches!(
        kind,
        ItemKind::Report | ItemKind::DataSet | ItemKind::ReportPart | ItemKind::Kpi
    );
    let normal = |bytes: &[u8]| {
        crate::xml::decode(bytes)
            .ok()
            .map(|t| t.replace("\r\n", "\n").trim().to_owned())
    };
    let (true, Some(a), Some(b)) = (text, normal(a), normal(b)) else {
        return false;
    };
    if a == b {
        return true;
    }
    if kind == ItemKind::Kpi {
        let read = |text: &str| serde_json::from_str::<serde_json::Value>(text).ok();
        return read(&a).is_some_and(|a| Some(a) == read(&b));
    }
    match (
        crate::xml::parse(&a, usize::MAX),
        crate::xml::parse(&b, usize::MAX),
    ) {
        (Ok(a), Ok(b)) => same_xml(a.root_element(), b.root_element()),
        _ => false,
    }
}

fn same_xml(a: roxmltree::Node<'_, '_>, b: roxmltree::Node<'_, '_>) -> bool {
    fn attributes<'a>(node: roxmltree::Node<'a, '_>) -> Vec<(Option<&'a str>, &'a str, &'a str)> {
        let mut out: Vec<_> = node
            .attributes()
            .map(|a| (a.namespace(), a.name(), a.value()))
            .collect();
        out.sort_unstable();
        out
    }
    fn parts<'a, 'i>(node: roxmltree::Node<'a, 'i>) -> Vec<roxmltree::Node<'a, 'i>> {
        let has_elements = node.children().any(|c| c.is_element());
        node.children()
            .filter(|c| !(has_elements && c.is_text() && c.text().unwrap_or("").trim().is_empty()))
            .collect()
    }
    if a.is_element() != b.is_element() || a.is_text() != b.is_text() {
        return false;
    }
    if !a.is_element() {
        return a.text() == b.text();
    }
    let (inner_a, inner_b) = (parts(a), parts(b));
    a.tag_name() == b.tag_name()
        && attributes(a) == attributes(b)
        && inner_a.len() == inner_b.len()
        && inner_a.iter().zip(&inner_b).all(|(a, b)| same_xml(*a, *b))
}

/// Report servers do not tell names apart by case.
pub(crate) fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

fn same_definition(a: &DataSourceDefinition, b: &DataSourceDefinition) -> bool {
    // What one side does not know cannot be compared.
    if a.password_removed || b.password_removed {
        comparable(&a.clone().without_password()) == comparable(&b.clone().without_password())
    } else {
        comparable(a) == comparable(b)
    }
}

/// Without the fields that mean nothing for the way it signs in; servers fill
/// those with their own defaults.
fn comparable(definition: &DataSourceDefinition) -> DataSourceDefinition {
    let mut out = definition.clone();
    out.extension = out.extension.to_ascii_uppercase();
    out.connect_string = out.connect_string.trim().to_owned();
    out.password_removed = false;
    let asks = matches!(
        out.credentials,
        CredentialRetrieval::Prompt | CredentialRetrieval::Store
    );
    if !asks {
        out.windows_credentials = false;
        out.impersonate_user = false;
    }
    if out.credentials != CredentialRetrieval::Prompt {
        out.prompt = None;
    }
    if out.credentials != CredentialRetrieval::Store {
        out.user_name = None;
    }
    out.original_is_expression = false;
    out
}

pub(crate) fn same_binding(a: &DataSourceBinding, b: &DataSourceBinding) -> bool {
    match (a, b) {
        (DataSourceBinding::Shared { path: a }, DataSourceBinding::Shared { path: b }) => {
            path_key(a) == path_key(b)
        }
        (
            DataSourceBinding::Embedded { definition: a },
            DataSourceBinding::Embedded { definition: b },
        ) => same_definition(a, b),
        // A broken reference cannot be carried, so it is never a reason to write.
        (DataSourceBinding::Broken, _) => true,
        _ => false,
    }
}

fn same_parameter(a: &ParameterSetting, b: &ParameterSetting) -> bool {
    a.prompt.as_deref().unwrap_or("") == b.prompt.as_deref().unwrap_or("")
        && a.prompt_user == b.prompt_user
        && a.default_from_query == b.default_from_query
        && a.defaults.as_deref().unwrap_or(&[]) == b.defaults.as_deref().unwrap_or(&[])
}

/// The parts of a schedule in an order of their own. Servers write the same
/// schedule with other namespaces, spacing and order, and may leave out what
/// is false.
fn schedule_parts(xml: &str) -> Option<Vec<(String, String)>> {
    fn walk(node: roxmltree::Node<'_, '_>, path: &str, out: &mut Vec<(String, String)>) {
        let mut leaf = true;
        for child in node.children().filter(|c| c.is_element()) {
            leaf = false;
            walk(child, &format!("{path}/{}", child.tag_name().name()), out);
        }
        let value = crate::xml::text(node).trim().to_owned();
        if leaf && !value.eq_ignore_ascii_case("false") {
            out.push((path.to_owned(), value));
        }
    }
    let document = crate::xml::parse(xml, 1024 * 1024).ok()?;
    let mut out = Vec::new();
    walk(document.root_element(), "", &mut out);
    out.sort();
    Some(out)
}

/// The same moment, or the same time on the clock: a server in another time
/// zone may keep either.
fn same_time(a: &str, b: &str) -> bool {
    let read = |text: &str| {
        let at = chrono::DateTime::parse_from_rfc3339(text).ok();
        let clock = at
            .map(|at| at.naive_local())
            .or_else(|| chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").ok());
        (at, clock)
    };
    let (a, b) = (read(a), read(b));
    (a.0.is_some() && a.0 == b.0) || (a.1.is_some() && a.1 == b.1)
}

fn same_schedule(a: &str, b: &str) -> bool {
    if a.trim() == b.trim() {
        return true;
    }
    match (schedule_parts(a), schedule_parts(b)) {
        (Some(a), Some(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(&b)
                    .all(|(a, b)| a.0 == b.0 && (a.1 == b.1 || same_time(&a.1, &b.1)))
        }
        _ => false,
    }
}

/// Same report, delivery, schedule and parameters; ids, owners, run times and
/// whether it is on aside.
pub fn same_subscription(a: &Subscription, b: &Subscription) -> bool {
    let sorted = |values: &[NameValue]| {
        let mut v: Vec<(String, String)> = values
            .iter()
            .map(|v| (v.name.to_lowercase(), v.value.clone().unwrap_or_default()))
            .filter(|(_, value)| !value.is_empty())
            .collect();
        v.sort();
        v
    };
    a.data_driven == b.data_driven
        && a.description == b.description
        && a.delivery_extension == b.delivery_extension
        && a.event_type == b.event_type
        && a.shared_schedule.as_deref().map(str::to_lowercase)
            == b.shared_schedule.as_deref().map(str::to_lowercase)
        && (a.shared_schedule.is_some() || same_schedule(&a.match_data, &b.match_data))
        && sorted(&a.delivery_settings) == sorted(&b.delivery_settings)
        && sorted(&a.parameters) == sorted(&b.parameters)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ItemDataSource;

    fn with_source(definition: DataSourceDefinition) -> ItemState {
        ItemState {
            source: Some(definition),
            ..ItemState::default()
        }
    }

    #[test]
    fn server_defaults_are_not_differences() {
        let a = DataSourceDefinition::default();
        let b = DataSourceDefinition {
            prompt: Some("Enter a user name and password:".into()),
            extension: "sql".into(),
            ..a.clone()
        };
        assert!(
            differences(
                &with_source(a.clone()),
                &with_source(b),
                ItemKind::DataSource
            )
            .is_empty()
        );
        let c = DataSourceDefinition {
            connect_string: "Data Source=other".into(),
            ..a.clone()
        };
        assert_eq!(
            differences(&with_source(a), &with_source(c), ItemKind::DataSource),
            [Difference::Connection]
        );
    }

    #[test]
    fn line_ends_do_not_count_in_text_but_do_in_files() {
        let state = |c: &'static [u8]| ItemState {
            content: Some(Bytes::from_static(c)),
            ..ItemState::default()
        };
        let (a, b) = (state(b"<a>\r\n</a>"), state(b"\xEF\xBB\xBF<a>\n</a>\n"));
        assert!(differences(&a, &b, ItemKind::Report).is_empty());
        assert_eq!(
            differences(&a, &b, ItemKind::Resource),
            [Difference::Definition]
        );
    }

    #[test]
    fn bindings_compare_by_path_without_case() {
        let state = |path: &str| ItemState {
            settings: ItemSettings {
                data_sources: vec![ItemDataSource {
                    name: "S".into(),
                    binding: DataSourceBinding::Shared { path: path.into() },
                }],
                ..ItemSettings::default()
            },
            ..ItemState::default()
        };
        assert!(differences(&state("/A"), &state("/a"), ItemKind::Report).is_empty());
        assert_eq!(
            differences(&state("/A"), &state("/B"), ItemKind::Report),
            [Difference::DataSources]
        );
        // Nothing asked for, nothing to change.
        assert!(differences(&ItemState::default(), &state("/B"), ItemKind::Report).is_empty());
    }
}
