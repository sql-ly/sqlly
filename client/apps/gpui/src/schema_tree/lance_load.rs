//! Loads the Lance folders under a table: tags and branches from
//! `list_refs`, and the per-fragment statistics of a raw dataset. Unsupported or
//! denied listings become explanatory rows, never an empty folder.

use sqlly_core::ConnectionProfile;

use super::LoadState;
use super::lance_menu::{LanceFolderContent, LanceRefKind, LanceRefNode};
use super::model::{NodeKind, TreeNode};

/// The facts a loaded Lance folder lists, before they become tree nodes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LanceFolderListing {
    Refs(Vec<LanceRefNode>),
    Experiments(Vec<SavedExperiment>),
    Fragments {
        version: u64,
        /// Every fragment of the version, even when `fragments` is cut short.
        total: usize,
        fragments: Vec<FragmentRow>,
    },
    /// Child namespaces and tables inside a LanceDB namespace path.
    Namespaces(LanceNamespaceListing),
    /// The engine cannot list this; `detail` is its own message.
    Unavailable {
        reason: Unavailable,
        detail: String,
    },
}

/// Child namespaces and tables inside a LanceDB namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LanceNamespaceListing {
    /// Parent namespace path segments (`[]` for the root Namespaces folder).
    pub parent: Vec<String>,
    /// Child namespace names directly under `parent`.
    pub child_namespaces: Vec<String>,
    /// Table names directly inside `parent` (empty at the root).
    pub tables: Vec<String>,
}

/// Decodes a slash-delimited namespace path carried in `NodeKind::LanceFolder::table`.
pub(crate) fn parse_namespace_path(encoded: &str) -> Vec<String> {
    encoded
        .split('/')
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// A promoted Search Lab experiment preset, or a named saved search from the
/// search playground, saved for the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedExperiment {
    pub name: String,
    /// The dataset version it was measured on or pinned to; `None` is a
    /// saved search that follows the latest version.
    pub version: Option<u64>,
    pub saved_search: bool,
}

/// Presets larger than this are not experiment presets SQLLY wrote.
#[cfg(not(target_arch = "wasm32"))]
const MAX_PRESET_BYTES: u64 = 4 * 1024 * 1024;

/// Reads the saved presets in `directory` whose dataset is `dataset_id`
/// (`<profile uuid>:<table>`, as Search Lab records it), sorted by name.
/// A missing directory is no presets; unreadable or foreign files are skipped.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn saved_experiments(
    directory: &std::path::Path,
    dataset_id: &str,
) -> Vec<SavedExperiment> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut experiments: Vec<SavedExperiment> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter(|path| {
            std::fs::metadata(path)
                .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_PRESET_BYTES)
        })
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .filter_map(|text| sqlly_retrieval::ExperimentPreset::from_json(&text).ok())
        .filter(|preset| preset.spec().resolved_dataset().id.as_str() == dataset_id)
        .map(|preset| SavedExperiment {
            name: preset.name().to_owned(),
            version: Some(preset.spec().resolved_dataset().version),
            saved_search: false,
        })
        .collect();
    sort_experiments(&mut experiments);
    experiments
}

/// The named saved searches in `directory` (`<data dir>/SQLLY/saved-searches`)
/// for `table` on connection `profile_id`. Unreadable files are skipped.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn saved_searches(
    directory: &std::path::Path,
    profile_id: &str,
    table: &str,
) -> Vec<SavedExperiment> {
    let store = sqlly_services::retrieval_lab::saved_search::SavedSearchStore::new(directory);
    let mut searches: Vec<SavedExperiment> = store
        .list_for(profile_id, table)
        .unwrap_or_default()
        .into_iter()
        .map(|search| SavedExperiment {
            name: search.name,
            version: search.pinned_version,
            saved_search: true,
        })
        .collect();
    sort_experiments(&mut searches);
    searches
}

#[cfg(not(target_arch = "wasm32"))]
fn sort_experiments(experiments: &mut [SavedExperiment]) {
    experiments.sort_by(|left, right| {
        left.name
            .cmp(&right.name)
            .then(left.saved_search.cmp(&right.saved_search))
            .then(left.version.cmp(&right.version))
    });
}

fn experiment_title(experiment: &SavedExperiment) -> String {
    match (experiment.saved_search, experiment.version) {
        (false, version) => crate::localization::format(
            "lance.explorer.experiment_title",
            &[
                ("experiment_name", &experiment.name),
                ("version", &version.unwrap_or_default().to_string()),
            ],
        ),
        (true, Some(version)) => crate::localization::format(
            "lance.explorer.saved_search_title",
            &[
                ("search_name", &experiment.name),
                ("version", &version.to_string()),
            ],
        ),
        (true, None) => crate::localization::format(
            "lance.explorer.saved_search_latest_title",
            &[("search_name", &experiment.name)],
        ),
    }
}

/// One data fragment as the engine reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FragmentRow {
    pub id: u64,
    pub live_rows: u64,
    pub deleted_rows: u64,
    pub data_files: usize,
    /// `None` when any of its data file sizes is unknown.
    pub data_file_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unavailable {
    Unsupported,
    PermissionDenied,
}

pub(crate) async fn load_lance_folder(
    profile: &ConnectionProfile,
    table: &str,
    content: LanceFolderContent,
) -> Result<LanceFolderListing, String> {
    fetch(profile, table, content).await
}

#[cfg(not(target_arch = "wasm32"))]
async fn fetch(
    profile: &ConnectionProfile,
    table: &str,
    content: LanceFolderContent,
) -> Result<LanceFolderListing, String> {
    use sqlly_lance::{CancellationToken, LanceError};

    if content == LanceFolderContent::Experiments {
        // Local files only; no connection is opened for these.
        let directory = crate::lance::preset_directory().map_err(|error| error.to_string())?;
        let dataset_id = crate::lance::dataset_ref(profile, table, 1).id;
        let profile_id = profile.id.0.to_string();
        let table = table.to_owned();
        let search_dir = sqlly_services::retrieval_lab::saved_search::default_directory();
        let experiments = tokio::task::spawn_blocking(move || {
            let mut experiments = saved_experiments(&directory, dataset_id.as_str());
            experiments.extend(saved_searches(&search_dir, &profile_id, &table));
            sort_experiments(&mut experiments);
            experiments
        })
        .await
        .map_err(|error| error.to_string())?;
        return Ok(LanceFolderListing::Experiments(experiments));
    }
    let cancellation = CancellationToken::new();
    let client = sqlly_engines::lance::open_client_cancellable(profile, cancellation.clone())
        .await
        .map_err(|error| error.to_string())?;
    let adapter = client.adapter();
    let unavailable = |error: LanceError| match &error {
        LanceError::UnsupportedOperation { .. } => Ok(LanceFolderListing::Unavailable {
            reason: Unavailable::Unsupported,
            detail: adapter.describe_error(&error),
        }),
        LanceError::MutationPermissionDenied { .. } => Ok(LanceFolderListing::Unavailable {
            reason: Unavailable::PermissionDenied,
            detail: adapter.describe_error(&error),
        }),
        _ => Err(adapter.describe_error(&error)),
    };
    match content {
        LanceFolderContent::Refs => match adapter.list_refs(table, &cancellation).await {
            Ok(refs) => Ok(LanceFolderListing::Refs(ref_nodes(table, &refs))),
            Err(error) => unavailable(error),
        },
        LanceFolderContent::Experiments => unreachable!("handled before connecting"),
        LanceFolderContent::Fragments => {
            use sqlly_services::index_lab::{IndexLabError, fragment_statistics};
            match fragment_statistics(adapter, table, None, &cancellation).await {
                Ok(stats) => Ok(LanceFolderListing::Fragments {
                    version: stats.version,
                    total: stats.fragment_count,
                    fragments: stats
                        .fragments
                        .into_iter()
                        .map(|fragment| FragmentRow {
                            id: fragment.id,
                            live_rows: fragment.live_rows,
                            deleted_rows: fragment.deleted_rows,
                            data_files: fragment.data_files,
                            data_file_bytes: fragment.data_file_bytes,
                        })
                        .collect(),
                }),
                Err(IndexLabError::Resolve(error)) => unavailable(error),
                // Fragment files are read from a local dataset directory only.
                Err(IndexLabError::InvalidInput(detail)) => Ok(LanceFolderListing::Unavailable {
                    reason: Unavailable::Unsupported,
                    detail,
                }),
            }
        }
        LanceFolderContent::Namespaces => {
            let parent = parse_namespace_path(table);
            let child_namespaces = match adapter.list_namespaces(&parent, &cancellation).await {
                Ok(namespaces) => namespaces,
                Err(error) => return unavailable(error),
            };
            let tables = if parent.is_empty() {
                Vec::new()
            } else {
                match adapter
                    .list_tables_in_namespace(
                        &parent,
                        sqlly_lance::TablePageRequest::default(),
                        &cancellation,
                    )
                    .await
                {
                    Ok(page) => page.tables.into_iter().map(|t| t.name).collect(),
                    Err(error) => return unavailable(error),
                }
            };
            Ok(LanceFolderListing::Namespaces(LanceNamespaceListing {
                parent,
                child_namespaces,
                tables,
            }))
        }
    }
}

/// Creates a LanceDB namespace at `namespace_path` on a writable connection.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn create_lance_namespace(
    profile: &ConnectionProfile,
    namespace_path: &[String],
) -> Result<(), String> {
    let cancellation = sqlly_lance::CancellationToken::new();
    let adapter = crate::lance::management_backend::open_writable_adapter(profile, &cancellation)
        .await
        .map_err(|error| crate::lance::management::management_error_message(&error))?;
    adapter
        .create_namespace(namespace_path, &cancellation)
        .await
        .map_err(|error| adapter.describe_error(&error))
}

#[cfg(target_arch = "wasm32")]
#[allow(dead_code)]
pub(crate) async fn create_lance_namespace(
    _profile: &ConnectionProfile,
    _namespace_path: &[String],
) -> Result<(), String> {
    Err(crate::localization::text("lance.metadata.unsupported"))
}

/// Loads the top-level **Namespaces** folder for a LanceDB database when at
/// least one root namespace exists. Returns `None` for raw `.lance` datasets,
/// flat LanceDB databases with no namespaces, or backends that report
/// namespaces unavailable, keeping the explorer uncluttered.
pub(crate) async fn load_root_namespaces_folder(
    profile: &ConnectionProfile,
    parent_node_id: &str,
    depth: usize,
) -> Option<TreeNode> {
    if profile.database_type != sqlly_lang::sqlmodel::DatabaseType::LanceDb {
        return None;
    }
    let listing = load_lance_folder(profile, "", LanceFolderContent::Namespaces)
        .await
        .ok()?;
    root_namespaces_folder_node(listing, parent_node_id, depth)
}

/// Builds the expandable **Namespaces** folder node from a root namespace
/// listing, returning `None` when no root namespaces exist or the backend
/// reported namespaces unavailable.
pub(crate) fn root_namespaces_folder_node(
    listing: LanceFolderListing,
    parent_node_id: &str,
    depth: usize,
) -> Option<TreeNode> {
    let LanceFolderListing::Namespaces(ns_listing) = listing else {
        return None;
    };
    if ns_listing.child_namespaces.is_empty() && ns_listing.tables.is_empty() {
        return None;
    }
    let folder_id = format!("{parent_node_id}:ns");
    let children = folder_nodes(
        LanceFolderListing::Namespaces(ns_listing),
        &folder_id,
        depth + 1,
    );
    let mut folder = TreeNode::new(
        folder_id,
        "",
        NodeKind::LanceFolder {
            table: String::new(),
            content: LanceFolderContent::Namespaces,
        },
        depth,
    );
    folder.set_localized_title(|| {
        crate::localization::text(LanceFolderContent::Namespaces.title_key())
    });
    folder.children = children;
    folder.load_state = LoadState::Loaded;
    Some(folder)
}

/// Loads column names and Arrow types for a LanceDB table inside a non-empty
/// namespace using `adapter.schema_in_namespace(...)`.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn load_namespaced_table_columns(
    profile: &ConnectionProfile,
    namespace_path: &[String],
    table: &str,
) -> Result<Vec<(String, Option<String>)>, String> {
    let cancellation = sqlly_lance::CancellationToken::new();
    let client = sqlly_engines::lance::open_client_cancellable(profile, cancellation.clone())
        .await
        .map_err(|error| error.to_string())?;
    let adapter = client.adapter();
    let metadata = adapter
        .schema_in_namespace(namespace_path, table, None, &cancellation)
        .await
        .map_err(|error| adapter.describe_error(&error))?;
    Ok(metadata
        .arrow_schema
        .fields()
        .iter()
        .map(|field| (field.name().clone(), Some(field.data_type().to_string())))
        .collect())
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn load_namespaced_table_columns(
    _profile: &ConnectionProfile,
    _namespace_path: &[String],
    _table: &str,
) -> Result<Vec<(String, Option<String>)>, String> {
    Ok(Vec::new())
}

#[cfg(target_arch = "wasm32")]
async fn fetch(
    _profile: &ConnectionProfile,
    _table: &str,
    _content: LanceFolderContent,
) -> Result<LanceFolderListing, String> {
    Ok(LanceFolderListing::Unavailable {
        reason: Unavailable::Unsupported,
        detail: String::new(),
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn ref_nodes(
    table: &str,
    refs: &sqlly_lance::history::DatasetRefs,
) -> Vec<LanceRefNode> {
    let tags = refs.tags.iter().map(|tag| LanceRefNode {
        table: table.to_string(),
        kind: LanceRefKind::Tag,
        name: tag.name.clone(),
        branch: tag.branch.clone(),
        version: tag.version,
    });
    let branches = refs.branches.iter().map(|branch| LanceRefNode {
        table: table.to_string(),
        kind: LanceRefKind::Branch,
        name: branch.name.clone(),
        branch: branch.parent_branch.clone(),
        version: branch.parent_version,
    });
    tags.chain(branches).collect()
}

fn info_node(
    parent_id: &str,
    depth: usize,
    suffix: &str,
    wording: impl Fn() -> String + Send + Sync + 'static,
) -> TreeNode {
    let mut node = TreeNode::new(
        format!("{parent_id}:{suffix}"),
        "",
        NodeKind::LanceInfo,
        depth,
    );
    node.set_localized_title(wording);
    node.load_state = LoadState::Loaded;
    node
}

fn state_node(
    parent_id: &str,
    depth: usize,
    key: &'static str,
    detail: Option<String>,
) -> TreeNode {
    let mut node = TreeNode::new(
        format!("{parent_id}:state:{key}"),
        "",
        NodeKind::Error,
        depth,
    );
    node.set_localized_title(move || crate::localization::text(key));
    node.detail = detail.filter(|detail| !detail.is_empty());
    node.load_state = LoadState::Loaded;
    node
}

pub(crate) fn folder_nodes(
    listing: LanceFolderListing,
    node_id: &str,
    depth: usize,
) -> Vec<TreeNode> {
    match listing {
        LanceFolderListing::Refs(refs) if refs.is_empty() => {
            vec![state_node(node_id, depth, "lance.explorer.no_refs", None)]
        }
        LanceFolderListing::Experiments(experiments) if experiments.is_empty() => {
            vec![state_node(
                node_id,
                depth,
                "lance.explorer.no_experiments",
                None,
            )]
        }
        LanceFolderListing::Experiments(experiments) => experiments
            .into_iter()
            .enumerate()
            .map(|(index, experiment)| {
                info_node(node_id, depth, &format!("experiment:{index}"), move || {
                    experiment_title(&experiment)
                })
            })
            .collect(),
        LanceFolderListing::Refs(refs) => refs
            .into_iter()
            .map(|reference| ref_tree_node(node_id, depth, reference))
            .collect(),
        LanceFolderListing::Fragments {
            version,
            total,
            fragments,
        } => {
            let shown = fragments.len();
            let mut nodes = vec![info_node(node_id, depth, "count", move || {
                crate::localization::format(
                    "lance.explorer.fragment_count",
                    &[
                        ("count", &total.to_string()),
                        ("version", &version.to_string()),
                    ],
                )
            })];
            nodes.extend(fragments.into_iter().map(|fragment| {
                let suffix = format!("fragment:{}", fragment.id);
                info_node(node_id, depth, &suffix, move || {
                    let size = fragment.data_file_bytes.map_or_else(
                        || crate::localization::text("lance.explorer.fragment_size_unknown"),
                        crate::cell_hydration::human_size,
                    );
                    crate::localization::format(
                        "lance.explorer.fragment_row",
                        &[
                            ("fragment_id", &fragment.id.to_string()),
                            ("live_rows", &fragment.live_rows.to_string()),
                            ("deleted_rows", &fragment.deleted_rows.to_string()),
                            ("data_files", &fragment.data_files.to_string()),
                            ("size", &size),
                        ],
                    )
                })
            }));
            if shown < total {
                nodes.push(info_node(node_id, depth, "truncated", move || {
                    crate::localization::format(
                        "lance.explorer.fragments_truncated",
                        &[("shown", &shown.to_string()), ("count", &total.to_string())],
                    )
                }));
            }
            nodes
        }
        LanceFolderListing::Namespaces(listing) => {
            if listing.child_namespaces.is_empty() && listing.tables.is_empty() {
                let key = if listing.parent.is_empty() {
                    "lance.explorer.no_namespaces"
                } else {
                    "lance.explorer.namespace_empty"
                };
                return vec![state_node(node_id, depth, key, None)];
            }
            let mut nodes =
                Vec::with_capacity(listing.child_namespaces.len() + listing.tables.len());
            for child in listing.child_namespaces {
                let mut path = listing.parent.clone();
                path.push(child.clone());
                let encoded = path.join("/");
                let folder = TreeNode::new(
                    format!("{node_id}:ns:{child}"),
                    child,
                    NodeKind::LanceFolder {
                        table: encoded,
                        content: LanceFolderContent::Namespaces,
                    },
                    depth,
                );
                nodes.push(folder);
            }
            let schema = listing.parent.join("/");
            for table in listing.tables {
                let table_node = TreeNode::new(
                    format!("{node_id}:t:{table}"),
                    table.clone(),
                    NodeKind::Table {
                        schema: schema.clone(),
                        name: table,
                    },
                    depth,
                );
                nodes.push(table_node);
            }
            nodes
        }
        LanceFolderListing::Unavailable { reason, detail } => vec![match reason {
            Unavailable::Unsupported => {
                state_node(node_id, depth, "lance.metadata.unsupported", Some(detail))
            }
            Unavailable::PermissionDenied => state_node(
                node_id,
                depth,
                "lance.metadata.permission_denied",
                Some(detail),
            ),
        }],
    }
}

fn ref_detail_text(kind: LanceRefKind, branch: Option<&str>, version: &str) -> String {
    match (kind, branch) {
        (LanceRefKind::Tag, None) => {
            crate::localization::format("lance.explorer.tag_detail", &[("version", version)])
        }
        (LanceRefKind::Tag, Some(branch)) => crate::localization::format(
            "lance.explorer.tag_on_branch_detail",
            &[("branch_name", branch), ("version", version)],
        ),
        (LanceRefKind::Branch, _) => {
            crate::localization::format("lance.explorer.branch_detail", &[("version", version)])
        }
    }
}

fn ref_tree_node(parent_id: &str, depth: usize, reference: LanceRefNode) -> TreeNode {
    let kind_slug = match reference.kind {
        LanceRefKind::Tag => "tag",
        LanceRefKind::Branch => "branch",
    };
    let id = format!("{parent_id}:{kind_slug}:{}", reference.name);
    let name = reference.name.clone();
    let version = reference.version.to_string();
    let branch = reference.branch.clone();
    let kind = reference.kind;
    // The row reads like its sibling version rows: the bare name, with what
    // it is and where it points in the dim detail column. A "Tag release
    // (version 4)" title read as a command rather than an object.
    let mut node = TreeNode::new(id, name, NodeKind::LanceRef(reference), depth);
    node.set_localized_detail(move || ref_detail_text(kind, branch.as_deref(), &version));
    node.load_state = LoadState::Loaded;
    node
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(
        kind: LanceRefKind,
        name: &str,
        branch: Option<&str>,
        version: u64,
    ) -> LanceRefNode {
        LanceRefNode {
            table: "chunks".into(),
            kind,
            name: name.into(),
            branch: branch.map(str::to_owned),
            version,
        }
    }

    #[test]
    fn refs_become_openable_nodes_with_their_branch_and_version() {
        let nodes = folder_nodes(
            LanceFolderListing::Refs(vec![
                reference(LanceRefKind::Tag, "release", None, 4),
                reference(LanceRefKind::Tag, "trial", Some("exp"), 2),
                reference(LanceRefKind::Branch, "exp", None, 3),
            ]),
            "t:refs",
            5,
        );
        assert_eq!(nodes.len(), 3);
        assert!(nodes.iter().all(|node| node.depth == 5));
        // Bare names like the version rows; kind and version in the detail.
        assert_eq!(nodes[0].title, "release");
        assert_eq!(nodes[1].title, "trial");
        assert_eq!(nodes[2].title, "exp");
        let detail = |index: usize| nodes[index].detail.clone().unwrap_or_default();
        assert!(detail(0).contains('4'), "{}", detail(0));
        assert!(
            detail(1).contains("exp") && detail(1).contains('2'),
            "{}",
            detail(1)
        );
        assert!(detail(2).contains('3'), "{}", detail(2));
        assert_ne!(detail(0), detail(2), "a tag and a branch read differently");
        assert_eq!(nodes[0].id, "t:refs:tag:release");
        assert_eq!(nodes[2].id, "t:refs:branch:exp");
        assert!(matches!(&nodes[0].kind, NodeKind::LanceRef(node) if node.version == 4));
        assert!(!nodes[0].kind.is_expandable());
    }

    #[test]
    fn saved_searches_join_the_experiments_folder_for_their_table() {
        use sqlly_services::retrieval_lab::saved_search::{
            SavedSearch, SavedSearchConfig, SavedSearchInputs, SavedSearchMode, SavedSearchStore,
        };
        let directory = tempfile::tempdir().unwrap();
        assert!(saved_searches(&directory.path().join("missing"), "p", "t").is_empty());
        let store = SavedSearchStore::new(directory.path());
        let config = SavedSearchConfig {
            mode: SavedSearchMode::FullText,
            top_k: 5,
            vector_column: None,
            metric: None,
            execution: None,
            text_column: Some("text".into()),
            filter: None,
            filter_stage: None,
            rrf_rank_constant: None,
            linear_vector_weight: None,
            reranker: None,
        };
        let save = |name: &str, table: &str, version: Option<u64>| {
            let search = SavedSearch::new(
                name,
                "p",
                table,
                version,
                config.clone(),
                SavedSearchInputs::default(),
                false,
            )
            .unwrap();
            store.save(&search).unwrap();
        };
        save("pinned", "t", Some(7));
        save("latest", "t", None);
        save("other", "u", None);
        std::fs::write(directory.path().join("broken.json"), "{").unwrap();

        let found = saved_searches(directory.path(), "p", "t");
        assert_eq!(
            found
                .iter()
                .map(|search| search.name.as_str())
                .collect::<Vec<_>>(),
            ["latest", "pinned"]
        );
        assert!(found.iter().all(|search| search.saved_search));
        let nodes = folder_nodes(LanceFolderListing::Experiments(found), "t:exp", 3);
        assert!(nodes[0].title.contains("latest"));
        assert!(nodes[1].title.contains("pinned") && nodes[1].title.contains('7'));
        assert!(crate::explorer_search::is_rankable_object(&nodes[1].kind));
    }

    #[test]
    fn saved_experiments_are_listed_only_for_their_own_dataset() {
        let directory = tempfile::tempdir().unwrap();
        assert!(saved_experiments(&directory.path().join("missing"), "p:t").is_empty());
        std::fs::write(directory.path().join("junk.json"), "{not json").unwrap();
        std::fs::write(directory.path().join("notes.txt"), "ignored").unwrap();
        assert!(saved_experiments(directory.path(), "p:t").is_empty());

        let nodes = folder_nodes(
            LanceFolderListing::Experiments(vec![SavedExperiment {
                name: "hybrid-rrf".into(),
                version: Some(4),
                saved_search: false,
            }]),
            "t:exp",
            3,
        );
        assert_eq!(nodes.len(), 1);
        assert!(nodes[0].title.contains("hybrid-rrf") && nodes[0].title.contains('4'));
        assert!(crate::explorer_search::is_rankable_object(&nodes[0].kind));
        let empty = folder_nodes(LanceFolderListing::Experiments(Vec::new()), "t:exp", 3);
        assert_eq!(
            empty[0].title,
            crate::localization::text("lance.explorer.no_experiments")
        );
    }

    #[test]
    fn empty_or_unsupported_listings_explain_themselves() {
        let empty = folder_nodes(LanceFolderListing::Refs(Vec::new()), "t:refs", 1);
        assert_eq!(empty.len(), 1);
        assert!(matches!(empty[0].kind, NodeKind::Error));
        assert_eq!(
            empty[0].title,
            crate::localization::text("lance.explorer.no_refs")
        );
        let unsupported = folder_nodes(
            LanceFolderListing::Unavailable {
                reason: Unavailable::Unsupported,
                detail: "tags need Lance format 2.1".into(),
            },
            "t:refs",
            1,
        );
        assert_eq!(
            unsupported[0].title,
            crate::localization::text("lance.metadata.unsupported")
        );
        assert_eq!(
            unsupported[0].detail.as_deref(),
            Some("tags need Lance format 2.1")
        );
    }

    #[test]
    fn fragments_list_each_fragment_and_say_when_cut_short() {
        let fragment = |id, bytes| FragmentRow {
            id,
            live_rows: 90,
            deleted_rows: 10,
            data_files: 2,
            data_file_bytes: bytes,
        };
        let nodes = folder_nodes(
            LanceFolderListing::Fragments {
                version: 3,
                total: 5,
                fragments: vec![fragment(0, Some(2048)), fragment(7, None)],
            },
            "t:fragments",
            2,
        );
        assert_eq!(nodes.len(), 4);
        assert!(nodes[0].title.contains('5') && nodes[0].title.contains('3'));
        assert!(nodes[1].title.contains("90") && nodes[1].title.contains("10"));
        assert_eq!(nodes[2].id, "t:fragments:fragment:7");
        assert!(nodes[2].title.contains(&crate::localization::text(
            "lance.explorer.fragment_size_unknown"
        )));
        assert!(nodes[3].title.contains('2') && nodes[3].title.contains('5'));
        assert!(
            nodes
                .iter()
                .all(|node| matches!(node.kind, NodeKind::LanceInfo))
        );
    }

    #[test]
    fn experiment_and_fragment_nodes_relocalize_on_language_change() {
        let _en = crate::localization::test_language(sqlly_i18n::Language::English);
        let mut nodes = folder_nodes(
            LanceFolderListing::Experiments(vec![SavedExperiment {
                name: "hybrid-rrf".into(),
                version: Some(4),
                saved_search: false,
            }]),
            "t:exp",
            3,
        );
        nodes.extend(folder_nodes(
            LanceFolderListing::Fragments {
                version: 3,
                total: 5,
                fragments: vec![FragmentRow {
                    id: 7,
                    live_rows: 90,
                    deleted_rows: 10,
                    data_files: 2,
                    data_file_bytes: None,
                }],
            },
            "t:fragments",
            2,
        ));
        let english_titles: Vec<String> = nodes.iter().map(|node| node.title.clone()).collect();
        drop(_en);

        let _de = crate::localization::test_language(sqlly_i18n::Language::German);
        assert!(super::super::model::relocalize_titles(&mut nodes));
        for (node, en_title) in nodes.iter().zip(&english_titles) {
            assert_ne!(&node.title, en_title, "node {} did not relocalize", node.id);
        }
    }

    #[test]
    fn parse_namespace_path_handles_root_and_nested_paths() {
        assert!(parse_namespace_path("").is_empty());
        assert!(parse_namespace_path(" / ").is_empty());
        assert_eq!(parse_namespace_path("analytics"), vec!["analytics"]);
        assert_eq!(
            parse_namespace_path("analytics/events/raw"),
            vec!["analytics", "events", "raw"]
        );
    }

    #[test]
    fn namespaces_become_expandable_folders_and_nested_tables() {
        let nodes = folder_nodes(
            LanceFolderListing::Namespaces(LanceNamespaceListing {
                parent: vec!["analytics".into()],
                child_namespaces: vec!["staging".into()],
                tables: vec!["events".into(), "metrics".into()],
            }),
            "db:ns:analytics",
            3,
        );
        assert_eq!(nodes.len(), 3);
        assert!(nodes.iter().all(|node| node.depth == 3));
        assert_eq!(nodes[0].id, "db:ns:analytics:ns:staging");
        assert_eq!(nodes[0].title, "staging");
        assert!(nodes[0].kind.is_expandable());
        assert!(matches!(
            &nodes[0].kind,
            NodeKind::LanceFolder {
                table,
                content: LanceFolderContent::Namespaces
            } if table == "analytics/staging"
        ));
        assert_eq!(nodes[1].id, "db:ns:analytics:t:events");
        assert!(matches!(
            &nodes[1].kind,
            NodeKind::Table { schema, name } if schema == "analytics" && name == "events"
        ));
        assert_eq!(nodes[2].id, "db:ns:analytics:t:metrics");
    }

    #[test]
    fn empty_root_and_child_namespaces_show_explanatory_state_nodes() {
        let root_empty = folder_nodes(
            LanceFolderListing::Namespaces(LanceNamespaceListing {
                parent: Vec::new(),
                child_namespaces: Vec::new(),
                tables: Vec::new(),
            }),
            "db:ns",
            2,
        );
        assert_eq!(root_empty.len(), 1);
        assert!(matches!(root_empty[0].kind, NodeKind::Error));
        assert!(root_empty[0].id.ends_with("lance.explorer.no_namespaces"));

        let child_empty = folder_nodes(
            LanceFolderListing::Namespaces(LanceNamespaceListing {
                parent: vec!["analytics".into()],
                child_namespaces: Vec::new(),
                tables: Vec::new(),
            }),
            "db:ns:analytics",
            3,
        );
        assert_eq!(child_empty.len(), 1);
        assert!(matches!(child_empty[0].kind, NodeKind::Error));
        assert!(
            child_empty[0]
                .id
                .ends_with("lance.explorer.namespace_empty")
        );
    }

    #[test]
    fn root_namespaces_folder_is_omitted_when_empty_or_unavailable() {
        assert!(
            root_namespaces_folder_node(
                LanceFolderListing::Namespaces(LanceNamespaceListing {
                    parent: Vec::new(),
                    child_namespaces: Vec::new(),
                    tables: Vec::new(),
                }),
                "srv:db:main",
                2,
            )
            .is_none(),
            "flat LanceDB databases without namespaces must not show an empty Namespaces folder"
        );
        assert!(
            root_namespaces_folder_node(
                LanceFolderListing::Unavailable {
                    reason: Unavailable::Unsupported,
                    detail: "raw dataset".into(),
                },
                "srv:db:main",
                2,
            )
            .is_none()
        );
    }

    #[test]
    fn root_namespaces_folder_preloads_child_namespaces_and_preserves_names_on_relocalize() {
        let _en = crate::localization::test_language(sqlly_i18n::Language::English);
        let folder = root_namespaces_folder_node(
            LanceFolderListing::Namespaces(LanceNamespaceListing {
                parent: Vec::new(),
                child_namespaces: vec!["analytics".into(), "ml".into()],
                tables: Vec::new(),
            }),
            "srv:db:main",
            2,
        )
        .expect("non-empty namespaces should produce a Namespaces folder");
        assert_eq!(folder.id, "srv:db:main:ns");
        assert_eq!(folder.depth, 2);
        assert_eq!(folder.load_state, LoadState::Loaded);
        assert_eq!(folder.children.len(), 2);
        assert_eq!(folder.children[0].title, "analytics");
        assert_eq!(folder.children[0].depth, 3);
        assert_eq!(folder.children[1].title, "ml");
        assert!(matches!(
            &folder.kind,
            NodeKind::LanceFolder {
                table,
                content: LanceFolderContent::Namespaces
            } if table.is_empty()
        ));
        let en_root_title = folder.title.clone();
        drop(_en);

        let _de = crate::localization::test_language(sqlly_i18n::Language::German);
        let mut nodes = vec![folder];
        super::super::model::relocalize_titles(&mut nodes);
        // Child namespace titles are user data and must NOT be overwritten.
        assert_eq!(nodes[0].children[0].title, "analytics");
        assert_eq!(nodes[0].children[1].title, "ml");
        // Root folder keeps a valid localized title.
        assert!(!nodes[0].title.is_empty());
        let _ = en_root_title;
    }
}
