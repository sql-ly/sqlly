//! Explorer menus and tree nodes for Lance tables (spec §5): browse,
//! inspect, search, compare versions, create index, export, copy query or
//! code, open source, refresh, plus the tag/branch and fragment nodes.

use sqlly_core::ConnectionProfile;
use sqlly_lang::sqlmodel::DatabaseType;

use super::ExplorerActionContext;
use super::menus::{ExplorerMenuAction, MenuAvailability, MenuEntry};
use crate::table_actions::ColumnDescriptor;

/// A Lance-specific explorer action, routed to `AppView`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LanceMenuAction {
    Browse,
    Overview,
    InspectSchema,
    RunSearch,
    CompareVersions,
    CreateIndex,
    Export,
    OpenSource,
    /// A SQLLY query tab on the connection, in DataFusion SQL.
    NewSqlQuery,
    /// The same, starting from `EXPLAIN` (never `EXPLAIN ANALYZE`).
    ExplainSql,
    CopySelectSql,
    CopyPythonCode,
    /// Open the tag or branch a `LanceRef` node names, read-only.
    OpenRef,
    /// Open the retained version a `DatasetVersion` node names, read-only.
    OpenVersion,
    /// Open a "New Lance table" tab on the connection (Tables create form).
    NewTable,
    /// Prompt for a namespace name and create it on the LanceDB connection.
    CreateNamespace,
}

/// The table a dataset-version node belongs to: its parent Versions folder
/// (`<folder id>:version:<n>`) names it.
pub fn version_table(roots: &[super::model::TreeNode], node_id: &str) -> Option<String> {
    let (folder_id, _) = node_id.rsplit_once(":version:")?;
    match &super::model::find_node(roots, folder_id)?.kind {
        super::NodeKind::VersionsFolder { table, .. } => Some(table.clone()),
        _ => None,
    }
}

/// A tag or branch listed under a Lance table's Versions folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanceRefNode {
    pub table: String,
    pub kind: LanceRefKind,
    pub name: String,
    /// The tag's branch (`None` is main), or the branch's parent branch.
    pub branch: Option<String>,
    /// The tag's version, or the version a branch was created from.
    pub version: u64,
}

/// What a [`super::NodeKind::LanceFolder`] lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanceFolderContent {
    /// Tags and branches (`list_refs`).
    Refs,
    /// Search Lab experiments saved (promoted) for this table.
    Experiments,
    /// The resolved version's fragment summary (raw datasets only).
    Fragments,
    /// LanceDB child namespaces (`list_namespaces`) and tables inside a namespace
    /// (`list_tables_in_namespace`).
    Namespaces,
}

impl LanceFolderContent {
    pub fn title_key(self) -> &'static str {
        match self {
            Self::Refs => "lance.explorer.refs_folder",
            Self::Experiments => "lance.explorer.experiments_folder",
            Self::Fragments => "lance.explorer.fragments_folder",
            Self::Namespaces => "lance.explorer.namespaces_folder",
        }
    }

    pub fn glyph(self) -> &'static str {
        match self {
            Self::Refs => "REF",
            Self::Experiments => "EXP",
            Self::Fragments => "FR",
            Self::Namespaces => "NS",
        }
    }
}

/// Context-menu actions available on a LanceDB Namespaces folder or namespace node.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LanceNamespaceMenuAction {
    CreateNamespace,
    Refresh,
}

/// Whether a LanceDB namespace context-menu action is enabled for `facts`.
#[allow(dead_code)]
pub fn lance_namespace_action_enabled(
    action: LanceNamespaceMenuAction,
    facts: &LanceMenuFacts,
) -> bool {
    if !facts.has_connection {
        return false;
    }
    match action {
        LanceNamespaceMenuAction::CreateNamespace => facts.writable && !facts.remote,
        LanceNamespaceMenuAction::Refresh => !facts.is_loading,
    }
}

/// Localized label for the "Create Namespace" context-menu action.
#[allow(dead_code)]
pub fn lance_namespace_create_label() -> String {
    crate::localization::text("lance.explorer.menu_create_namespace")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanceRefKind {
    Tag,
    Branch,
}

impl LanceRefNode {
    /// What opening this node reads: a main-branch tag by version, anything
    /// else through a branch checkout.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn checkout(&self) -> crate::lance::model::LanceCheckout {
        match self.kind {
            LanceRefKind::Tag => crate::lance::model::LanceCheckout::tag(
                self.name.clone(),
                self.branch.clone(),
                self.version,
            ),
            LanceRefKind::Branch => crate::lance::model::LanceCheckout::branch(self.name.clone()),
        }
    }
}

/// What the Lance table menu knows without any I/O: the owning profile and
/// the columns already loaded under the node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LanceMenuFacts {
    pub has_connection: bool,
    pub is_loading: bool,
    /// The profile opted in to writes and does not enforce read-only.
    pub writable: bool,
    /// Object-store or managed connection (source files are not local).
    pub remote: bool,
    /// LanceDB directory connection (supports namespaces; raw `.lance` datasets do not).
    pub supports_namespaces: bool,
    /// A loaded column that looks like a media or source reference. A hint
    /// only: Open source files does not depend on it.
    pub media_column: Option<String>,
}

impl LanceMenuFacts {
    pub fn from_context(ctx: &ExplorerActionContext, availability: &MenuAvailability) -> Self {
        let profile = ctx.profile.as_deref();
        let db_type = profile.map_or(availability.db, |profile| profile.database_type);
        Self {
            has_connection: availability.has_connection,
            is_loading: availability.is_loading,
            writable: profile.is_some_and(profile_writable),
            remote: profile.is_some_and(|profile| profile.lance_remote.is_some()),
            supports_namespaces: db_type == DatabaseType::LanceDb,
            media_column: media_column(&ctx.columns),
        }
    }
}

pub fn profile_writable(profile: &ConnectionProfile) -> bool {
    !(profile.selects_only()
        || profile.enforce_read_only
        || crate::mutation_review::direct_write_refusal(profile).is_some())
}

/// The first loaded column whose name marks it as a media or source path.
/// Only names count: an arbitrary string column is never treated as a path.
pub fn media_column(columns: &[ColumnDescriptor]) -> Option<String> {
    const NAMES: [&str; 7] = [
        "uri",
        "path",
        "image",
        "image_uri",
        "media",
        "source",
        "url",
    ];
    NAMES.iter().find_map(|wanted| {
        columns
            .iter()
            .find(|column| {
                column.name.eq_ignore_ascii_case(wanted)
                    && !column.data_type.to_ascii_lowercase().contains("list")
            })
            .map(|column| column.name.clone())
    })
}

/// Whether `action` can run on a Lance table given `facts`.
pub fn lance_action_enabled(action: LanceMenuAction, facts: &LanceMenuFacts) -> bool {
    if !facts.has_connection {
        return false;
    }
    match action {
        // Index builds and table creation write to the dataset; object-store
        // and managed connections stay read-only.
        LanceMenuAction::CreateIndex | LanceMenuAction::NewTable => facts.writable && !facts.remote,
        // Namespaces are a LanceDB catalog feature (not raw `.lance` datasets)
        // and require a writable local connection.
        LanceMenuAction::CreateNamespace => {
            facts.writable && !facts.remote && facts.supports_namespaces
        }
        // Any local dataset can open the Media Explorer, which infers or
        // asks for the media column itself; requiring a recognised column
        // name here greyed the item out on ordinary local tables, and on
        // every table whose columns were not expanded yet. Object-store and
        // managed connections have no local source files.
        LanceMenuAction::OpenSource => !facts.remote,
        _ => true,
    }
}

fn lance_item(key: &'static str, action: LanceMenuAction, facts: &LanceMenuFacts) -> MenuEntry {
    MenuEntry::ActionOwned {
        label: crate::localization::text(key),
        action: ExplorerMenuAction::Lance(action),
        enabled: lance_action_enabled(action, facts),
    }
}

/// Leads the menu of a Lance Tables folder (and raw `.lance` connections).
pub(crate) fn lance_new_table_entries(facts: &LanceMenuFacts) -> Vec<MenuEntry> {
    vec![
        lance_item(
            "lance.explorer.menu_new_table",
            LanceMenuAction::NewTable,
            facts,
        ),
        MenuEntry::Separator,
    ]
}

/// Leads the menu of a LanceDB connection or database root: offers "New Table…"
/// plus "Create Namespace…" (omitted on raw `.lance` datasets, which have no
/// namespace catalog).
pub(crate) fn lance_database_menu_entries(facts: &LanceMenuFacts) -> Vec<MenuEntry> {
    let mut entries = vec![lance_item(
        "lance.explorer.menu_new_table",
        LanceMenuAction::NewTable,
        facts,
    )];
    if facts.supports_namespaces {
        entries.push(lance_item(
            "lance.explorer.menu_create_namespace",
            LanceMenuAction::CreateNamespace,
            facts,
        ));
    }
    entries.push(MenuEntry::Separator);
    entries
}

/// Leads the menu of a LanceDB Namespaces folder or child namespace node.
pub(crate) fn lance_namespace_folder_entries(facts: &LanceMenuFacts) -> Vec<MenuEntry> {
    if !facts.supports_namespaces {
        return Vec::new();
    }
    vec![
        lance_item(
            "lance.explorer.menu_create_namespace",
            LanceMenuAction::CreateNamespace,
            facts,
        ),
        MenuEntry::Separator,
    ]
}

pub(crate) fn lance_table_menu_entries(facts: &LanceMenuFacts) -> Vec<MenuEntry> {
    use LanceMenuAction as L;
    vec![
        lance_item("lance.explorer.menu_browse", L::Browse, facts),
        lance_item("lance.explorer.menu_overview", L::Overview, facts),
        lance_item(
            "lance.explorer.menu_inspect_schema",
            L::InspectSchema,
            facts,
        ),
        MenuEntry::Separator,
        lance_item("lance.explorer.menu_run_search", L::RunSearch, facts),
        lance_item(
            "lance.explorer.menu_compare_versions",
            L::CompareVersions,
            facts,
        ),
        lance_item("lance.explorer.menu_create_index", L::CreateIndex, facts),
        lance_item("lance.explorer.menu_export", L::Export, facts),
        lance_item("lance.explorer.menu_open_source", L::OpenSource, facts),
        MenuEntry::Separator,
        lance_item("lance.explorer.menu_new_sql", L::NewSqlQuery, facts),
        lance_item("lance.explorer.menu_explain_sql", L::ExplainSql, facts),
        MenuEntry::SubmenuOwned {
            label: crate::localization::text("lance.explorer.menu_copy_group"),
            enabled: true,
            entries: vec![
                MenuEntry::ActionOwned {
                    label: crate::localization::text("explorer.menus.copy_name"),
                    action: ExplorerMenuAction::CopyName,
                    enabled: true,
                },
                lance_item("lance.explorer.menu_copy_sql", L::CopySelectSql, facts),
                lance_item("lance.explorer.menu_copy_python", L::CopyPythonCode, facts),
            ],
        },
        MenuEntry::Separator,
        MenuEntry::ActionOwned {
            label: crate::localization::text("explorer.menus.refresh"),
            action: ExplorerMenuAction::Refresh,
            enabled: !facts.is_loading,
        },
    ]
}

/// A retained version: open it read-only (never a checkout of head), compare
/// it with the current version in Time Machine (older versions only), or
/// copy its number.
pub(crate) fn lance_version_menu_entries(
    facts: &LanceMenuFacts,
    is_current: bool,
) -> Vec<MenuEntry> {
    let mut entries = vec![lance_item(
        "lance.explorer.menu_open_version",
        LanceMenuAction::OpenVersion,
        facts,
    )];
    if !is_current {
        entries.push(lance_item(
            "lance.explorer.menu_compare_with_current",
            LanceMenuAction::CompareVersions,
            facts,
        ));
    }
    entries.push(MenuEntry::ActionOwned {
        label: crate::localization::text("explorer.menus.copy_name"),
        action: ExplorerMenuAction::CopyName,
        enabled: true,
    });
    entries
}

pub(crate) fn lance_ref_menu_entries(facts: &LanceMenuFacts) -> Vec<MenuEntry> {
    vec![
        lance_item(
            "lance.explorer.menu_open_ref",
            LanceMenuAction::OpenRef,
            facts,
        ),
        MenuEntry::ActionOwned {
            label: crate::localization::text("explorer.menus.copy_name"),
            action: ExplorerMenuAction::CopyName,
            enabled: true,
        },
    ]
}

/// `SELECT * FROM "table" LIMIT 100`, labelled as DataFusion SQL. Lance SQL
/// registers each table under its own single name, so no schema prefix.
pub fn select_sql(table: &str, explain: bool) -> String {
    format!(
        "-- {}\n{}SELECT *\nFROM {}\nLIMIT 100",
        crate::localization::format("lance.sql.editor_header", &[("table_name", table)]),
        if explain { "EXPLAIN " } else { "" },
        quote_identifier(table)
    )
}

/// A DataFusion identifier: double-quoted, embedded quotes doubled. Kept here
/// (rather than in `crate::lance`) because the explorer menu also builds for
/// the browser, where the Lance module is not compiled.
fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// A Python snippet that opens the same table with the Lance or LanceDB SDK.
/// Credentials are never included; cloud connections read them from the
/// environment the SDK uses.
#[allow(dead_code)]
pub fn python_code(profile: &ConnectionProfile, table: &str) -> String {
    python_code_in_namespace(profile, table, &[])
}

/// Same as [`python_code`], passing `namespace=[...]` to `db.open_table` when
/// `namespace` is non-empty on a LanceDB connection.
pub fn python_code_in_namespace(
    profile: &ConnectionProfile,
    table: &str,
    namespace: &[String],
) -> String {
    let location = python_string(&profile.server);
    let table_literal = python_string(table);
    match profile.database_type {
        DatabaseType::Lance => format!(
            "import lance\n\nds = lance.dataset({location})\nprint(ds.to_table(limit=100).to_pandas())\n"
        ),
        _ if namespace.is_empty() => format!(
            "import lancedb\n\ndb = lancedb.connect({location})\ntable = db.open_table({table_literal})\nprint(table.search().limit(100).to_pandas())\n"
        ),
        _ => {
            let ns_literal = serde_json::to_string(namespace).unwrap_or_else(|_| "[]".into());
            format!(
                "import lancedb\n\ndb = lancedb.connect({location})\ntable = db.open_table({table_literal}, namespace={ns_literal})\nprint(table.search().limit(100).to_pandas())\n"
            )
        }
    }
}

/// A JSON string literal is a valid Python string literal for any text.
fn python_string(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> LanceMenuFacts {
        LanceMenuFacts {
            has_connection: true,
            writable: true,
            supports_namespaces: true,
            media_column: Some("image_uri".into()),
            ..Default::default()
        }
    }

    fn column(name: &str, data_type: &str) -> ColumnDescriptor {
        ColumnDescriptor {
            name: name.into(),
            data_type: data_type.into(),
            nullable: true,
        }
    }

    fn enabled(entries: &[MenuEntry]) -> Vec<(LanceMenuAction, bool)> {
        let mut out = Vec::new();
        for entry in entries {
            match entry {
                MenuEntry::ActionOwned {
                    action: ExplorerMenuAction::Lance(action),
                    enabled,
                    ..
                } => out.push((*action, *enabled)),
                MenuEntry::SubmenuOwned { entries, .. } => out.extend(enabled(entries)),
                _ => {}
            }
        }
        out
    }

    #[test]
    fn every_spec_action_is_listed_and_enabled_when_possible() {
        let listed = enabled(&lance_table_menu_entries(&facts()));
        for action in [
            LanceMenuAction::Browse,
            LanceMenuAction::Overview,
            LanceMenuAction::InspectSchema,
            LanceMenuAction::RunSearch,
            LanceMenuAction::CompareVersions,
            LanceMenuAction::CreateIndex,
            LanceMenuAction::Export,
            LanceMenuAction::OpenSource,
            LanceMenuAction::NewSqlQuery,
            LanceMenuAction::ExplainSql,
            LanceMenuAction::CopySelectSql,
            LanceMenuAction::CopyPythonCode,
        ] {
            assert!(listed.contains(&(action, true)), "{action:?}");
        }
        assert!(
            !listed
                .iter()
                .any(|(action, _)| *action == LanceMenuAction::OpenRef)
        );
    }

    #[test]
    fn read_only_profiles_cannot_create_indexes() {
        let mut facts = facts();
        facts.writable = false;
        assert!(!lance_action_enabled(LanceMenuAction::CreateIndex, &facts));
        assert!(!lance_action_enabled(LanceMenuAction::NewTable, &facts));
        assert!(lance_action_enabled(LanceMenuAction::Browse, &facts));
        assert!(lance_action_enabled(LanceMenuAction::Export, &facts));
    }

    #[test]
    fn remote_profiles_cannot_create_indexes_or_tables() {
        let mut facts = facts();
        facts.writable = true;
        facts.remote = true;
        assert!(!lance_action_enabled(LanceMenuAction::CreateIndex, &facts));
        assert!(!lance_action_enabled(LanceMenuAction::NewTable, &facts));
        assert!(lance_action_enabled(LanceMenuAction::Browse, &facts));
        assert!(lance_action_enabled(LanceMenuAction::Export, &facts));
    }

    #[test]
    fn open_source_needs_only_a_local_dataset() {
        let mut facts = facts();
        assert!(lance_action_enabled(LanceMenuAction::OpenSource, &facts));
        facts.media_column = None;
        assert!(
            lance_action_enabled(LanceMenuAction::OpenSource, &facts),
            "the Media Explorer picks the column itself"
        );
        facts.remote = true;
        assert!(!lance_action_enabled(LanceMenuAction::OpenSource, &facts));
    }

    #[test]
    fn nothing_runs_without_a_connection() {
        let facts = LanceMenuFacts::default();
        for (action, enabled) in enabled(&lance_table_menu_entries(&facts)) {
            assert!(!enabled, "{action:?}");
        }
        assert_eq!(
            enabled(&lance_ref_menu_entries(&facts)),
            vec![(LanceMenuAction::OpenRef, false)]
        );
    }

    #[test]
    fn media_columns_are_found_by_name_only() {
        assert_eq!(
            media_column(&[column("title", "Utf8"), column("Image_URI", "Utf8")]),
            Some("Image_URI".into())
        );
        assert_eq!(media_column(&[column("title", "Utf8")]), None);
        assert_eq!(
            media_column(&[column("path", "List(Utf8)")]),
            None,
            "a list of paths is not one source reference"
        );
    }

    #[test]
    fn select_sql_uses_one_quoted_name_and_explain_is_never_analyze() {
        let sql = select_sql("My \"Table\"", false);
        assert!(sql.contains("FROM \"My \"\"Table\"\"\""), "{sql}");
        assert!(!sql.contains("main"), "{sql}");
        let explain = select_sql("chunks", true);
        assert!(explain.contains("EXPLAIN SELECT"), "{explain}");
        assert!(!explain.contains("ANALYZE"), "{explain}");
    }

    #[test]
    fn python_code_matches_the_backend_and_escapes_literals() {
        let mut profile = ConnectionProfile::sql_login(
            "local",
            "/data/it's \"here\"",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::LanceDb;
        let code = python_code(&profile, "chunks");
        assert!(
            code.contains("lancedb.connect(\"/data/it's \\\"here\\\"\")"),
            "{code}"
        );
        assert!(code.contains("open_table(\"chunks\")"), "{code}");
        profile.database_type = DatabaseType::Lance;
        let code = python_code(&profile, "chunks");
        assert!(code.starts_with("import lance\n"), "{code}");
        assert!(!code.contains("lancedb"), "{code}");
    }

    #[test]
    fn ref_nodes_open_main_tags_by_version_and_branches_by_checkout() {
        let tag = LanceRefNode {
            table: "chunks".into(),
            kind: LanceRefKind::Tag,
            name: "release".into(),
            branch: None,
            version: 5,
        };
        assert_eq!(tag.checkout().main_version(), Some(5));
        let branch = LanceRefNode {
            kind: LanceRefKind::Branch,
            name: "exp".into(),
            branch: None,
            ..tag.clone()
        };
        assert!(branch.checkout().is_branch_checkout());
    }

    #[test]
    fn namespace_folder_and_create_action_follow_writability() {
        assert_eq!(
            LanceFolderContent::Namespaces.title_key(),
            "lance.explorer.namespaces_folder"
        );
        assert_eq!(LanceFolderContent::Namespaces.glyph(), "NS");

        let mut f = facts();
        assert!(lance_namespace_action_enabled(
            LanceNamespaceMenuAction::CreateNamespace,
            &f
        ));
        assert!(lance_namespace_action_enabled(
            LanceNamespaceMenuAction::Refresh,
            &f
        ));

        f.writable = false;
        assert!(!lance_namespace_action_enabled(
            LanceNamespaceMenuAction::CreateNamespace,
            &f
        ));
        assert!(lance_namespace_action_enabled(
            LanceNamespaceMenuAction::Refresh,
            &f
        ));

        f.writable = true;
        f.remote = true;
        assert!(!lance_namespace_action_enabled(
            LanceNamespaceMenuAction::CreateNamespace,
            &f
        ));

        f.remote = false;
        f.is_loading = true;
        assert!(!lance_namespace_action_enabled(
            LanceNamespaceMenuAction::Refresh,
            &f
        ));

        let disconnected = LanceMenuFacts::default();
        assert!(!lance_namespace_action_enabled(
            LanceNamespaceMenuAction::CreateNamespace,
            &disconnected
        ));
        assert!(!lance_namespace_action_enabled(
            LanceNamespaceMenuAction::Refresh,
            &disconnected
        ));
    }

    #[test]
    fn database_and_namespace_menus_respect_lancedb_vs_raw_and_writability() {
        // Writable LanceDB database root: both NewTable and CreateNamespace enabled.
        let writable_db = facts();
        assert_eq!(
            enabled(&lance_database_menu_entries(&writable_db)),
            vec![
                (LanceMenuAction::NewTable, true),
                (LanceMenuAction::CreateNamespace, true),
            ]
        );
        assert_eq!(
            enabled(&lance_namespace_folder_entries(&writable_db)),
            vec![(LanceMenuAction::CreateNamespace, true)]
        );

        // Read-only LanceDB: CreateNamespace is listed but disabled.
        let mut ro_db = facts();
        ro_db.writable = false;
        assert_eq!(
            enabled(&lance_database_menu_entries(&ro_db)),
            vec![
                (LanceMenuAction::NewTable, false),
                (LanceMenuAction::CreateNamespace, false),
            ]
        );
        assert_eq!(
            enabled(&lance_namespace_folder_entries(&ro_db)),
            vec![(LanceMenuAction::CreateNamespace, false)]
        );

        // Remote LanceDB: CreateNamespace is disabled.
        let mut remote_db = facts();
        remote_db.remote = true;
        assert!(!lance_action_enabled(
            LanceMenuAction::CreateNamespace,
            &remote_db
        ));

        // Raw `.lance` dataset: CreateNamespace is omitted completely.
        let mut raw = facts();
        raw.supports_namespaces = false;
        assert_eq!(
            enabled(&lance_database_menu_entries(&raw)),
            vec![(LanceMenuAction::NewTable, true)]
        );
        assert!(lance_namespace_folder_entries(&raw).is_empty());
        assert!(!lance_action_enabled(
            LanceMenuAction::CreateNamespace,
            &raw
        ));
    }

    #[test]
    fn python_code_in_namespace_includes_namespace_kwarg_only_when_nested() {
        let mut profile = ConnectionProfile::sql_login(
            "local",
            "/data/mydb",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::LanceDb;
        let root = python_code_in_namespace(&profile, "events", &[]);
        assert!(root.contains("open_table(\"events\")"), "{root}");
        assert!(!root.contains("namespace="), "{root}");

        let nested =
            python_code_in_namespace(&profile, "events", &["analytics".into(), "staging".into()]);
        assert!(
            nested.contains("open_table(\"events\", namespace=[\"analytics\",\"staging\"])"),
            "{nested}"
        );
    }
}
