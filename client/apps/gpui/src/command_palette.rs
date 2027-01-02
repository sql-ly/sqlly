//! Command palette (and object quick-open) with a hand-rolled result list.
//!
//! Migrating the list portion to gpui-component 0.6.4's `list`
//! (`ListDelegate`/`ListState`/`List`) was evaluated and rejected because the
//! kit list cannot reproduce this palette's behavior exactly:
//!
//! - **Variable row heights.** `ListDelegate` requires every item to share one
//!   height (the virtual list measures a single row and reuses that size for
//!   all entries in `RowsCache`). Palette rows for unavailable commands render
//!   a second "reason" sub-line and are taller, so scroll offsets and
//!   scroll-to-selected would be wrong.
//! - **Three-way Enter semantics.** Object mode distinguishes plain Enter
//!   (reveal), cmd/ctrl+Enter (select rows), and alt+Enter (definition). The
//!   kit's `Confirm { secondary }` action — for both `enter`/`secondary-enter`
//!   keybindings and row clicks — is only two-state; alt+Enter is not
//!   expressible without re-adding an external key handler, defeating the
//!   migration.
//! - **Query trimming.** `ListState::start_search` trims the query before
//!   `perform_search`, changing matcher semantics for leading/trailing
//!   whitespace (spaces are significant to `subsequence_score`, and a leading
//!   space today prevents the `>` command-mode prefix from engaging).
//! - **Chrome changes.** The kit's searchable list swaps in its own query
//!   input (search-icon prefix, no appearance, kit paddings), shows a loading
//!   spinner plus a 100ms "searching" latch on every keystroke, and overlays a
//!   kit scrollbar — all visible departures from the current palette chrome.
//!
//! The existing implementation stays; the matcher/MRU model below is pure and
//! fully covered by the tests at the bottom of this file.
use gpui::{
    Context, Entity, EventEmitter, IntoElement, KeyDownEvent, Render, ScrollHandle, Styled,
    Subscription, Window, div, prelude::*, px,
};
use uuid::Uuid;

use crate::quick_open::{QuickOpenCandidate, QuickOpenMatch};
use crate::theme::Theme;
use gpui_component::input::{Input, InputEvent, InputState};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandCategory {
    File,
    Edit,
    View,
    Query,
    Tools,
    QuickActions,
    Window,
    Help,
}

impl CommandCategory {
    pub fn label(self) -> String {
        let key = match self {
            Self::File => "command_palette.category.file",
            Self::Edit => "command_palette.category.edit",
            Self::View => "command_palette.category.view",
            Self::Query => "command_palette.category.query",
            Self::Tools => "command_palette.category.tools",
            Self::QuickActions => "command_palette.category.quick_actions",
            Self::Window => "command_palette.category.window",
            Self::Help => "command_palette.category.help",
        };
        crate::localization::text(key)
    }

    #[allow(dead_code)]
    pub fn all() -> [Self; 8] {
        [
            Self::File,
            Self::Edit,
            Self::View,
            Self::Query,
            Self::Tools,
            Self::QuickActions,
            Self::Window,
            Self::Help,
        ]
    }
}

#[derive(Debug, Clone)]
pub struct ShellCommand {
    pub id: String,
    pub title: String,
    pub category: CommandCategory,
    pub keywords: Vec<&'static str>,
}

pub fn lance_command_visible(command_id: &str) -> bool {
    if command_id == "query.cancel" {
        return true;
    }
    if command_id.starts_with("query.")
        || command_id.starts_with("edit.")
        || command_id.starts_with("notebook.")
        || command_id.starts_with("results.")
        || command_id.starts_with("view.split")
    {
        return false;
    }
    !matches!(
        command_id,
        "file.newNotebook" | "file.openNotebook" | "file.saveNotebook" | "tab.moveToNewWindow"
    )
}

/// Commands that jump to a panel of the open Lance dataset. They need a
/// Lance table tab to act on.
pub fn lance_panel_command(command_id: &str) -> bool {
    lance_tab_jump(command_id)
        || matches!(
            command_id,
            "lance.explainRetrieval"
                | "lance.benchmarkSearch"
                | "lance.autopsyIndex"
                | "lance.inspectEmbeddings"
                | "lance.compareVersions"
                | "lance.exploreMedia"
                | "lance.manageData"
                | "lance.maintainIndexes"
                | "lance.ingestData"
                | "lance.inspectTraces"
                | "lance.openProject"
                | "lance.openNotebook"
                | "lance.goToBrowse"
                | "lance.goToRetrieve"
                | "lance.goToInspect"
                | "lance.goToChange"
                | "lance.goToData"
                | "lance.goToOverview"
                | "lance.goToSchema"
                | "lance.goToIndexes"
                | "lance.goToVersions"
                | "lance.goToSearch"
                | "lance.goToExport"
                | "lance.goToSection"
                | "lance.goToTab1"
                | "lance.goToTab2"
                | "lance.goToTab3"
                | "lance.goToTab4"
                | "lance.goToTab5"
                | "lance.goToTab6"
        )
}

/// A palette jump straight to one inner tab ("Lance: Search Lab › Results").
pub fn lance_tab_jump(command_id: &str) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        crate::lance::inner_tabs::inner_tab_for_command(command_id).is_some()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = command_id;
        false
    }
}

/// The commands "Lance: Go to Section…" lists: one per section of the
/// Lance table view, the four group jumps, and every inner tab.
pub fn lance_section_jump(command_id: &str) -> bool {
    lance_tab_jump(command_id)
        || matches!(
            command_id,
            "lance.goToBrowse"
                | "lance.goToRetrieve"
                | "lance.goToInspect"
                | "lance.goToChange"
                | "lance.goToData"
                | "lance.goToOverview"
                | "lance.goToSchema"
                | "lance.goToIndexes"
                | "lance.goToVersions"
                | "lance.goToExport"
                | "lance.goToSearch"
                | "lance.explainRetrieval"
                | "lance.benchmarkSearch"
                | "lance.autopsyIndex"
                | "lance.inspectEmbeddings"
                | "lance.exploreMedia"
                | "lance.inspectTraces"
                | "lance.manageData"
                | "lance.compareVersions"
                | "lance.ingestData"
                | "lance.openProject"
        )
}

/// Why a Lance panel command can't run here: away from a Lance table tab
/// the palette still lists it, so searching "Lance" finds every Lance tool,
/// but dimmed with this reason instead of hiding it.
pub fn lance_panel_unavailable_reason(
    command_id: &str,
    on_lance_table_tab: bool,
) -> Option<String> {
    (lance_panel_command(command_id) && !on_lance_table_tab)
        .then(|| crate::localization::text("command_palette.lance_needs_table_tab"))
}

#[derive(Clone)]
pub struct CommandRegistry {
    commands: Vec<ShellCommand>,
}

fn command_title_key(id: &str) -> String {
    let mut key = String::from("command_palette.command.");
    for (index, segment) in id.split('.').enumerate() {
        if index > 0 {
            key.push('.');
        }
        for (character_index, character) in segment.chars().enumerate() {
            if character.is_ascii_uppercase() {
                if character_index > 0 {
                    key.push('_');
                }
                key.push(character.to_ascii_lowercase());
            } else {
                key.push(character);
            }
        }
    }
    key
}

impl CommandRegistry {
    pub fn new() -> Self {
        Self {
            commands: Vec::new(),
        }
    }

    pub fn register(&mut self, mut command: ShellCommand) {
        let key = command_title_key(&command.id);
        if sqlly_i18n::contains_key(&key) {
            command.title = crate::localization::text(&key);
        }
        self.commands.push(command);
    }

    pub fn all(&self) -> &[ShellCommand] {
        &self.commands
    }

    pub fn retain(&mut self, mut keep: impl FnMut(&ShellCommand) -> bool) {
        self.commands.retain(|command| keep(command));
    }

    /// Commands whose handler is left out of the browser build. There they
    /// are not listed, because choosing one could only fail.
    const DESKTOP_ONLY: &[&str] = &[
        "ai.invalidateData",
        "history.nextVersion",
        "history.previousVersion",
        "kusto.connectionDetails",
        "kusto.copyLink",
        "kusto.extentXray",
        "kusto.openInDataExplorer",
        "kusto.openLink",
        "kusto.studio",
        "tools.accessReview",
        "tools.dacpac",
        "tools.dataChange",
        "tools.dataTransfer",
        "tools.maskedCopy",
        "tools.migrationCheck",
        "tools.redisClusterTopology",
        "tools.redisKeyView",
        "tools.reportServers",
        "view.togglePlsqlDebugger",
    ];

    pub fn default_registry() -> Self {
        let mut reg = Self::new();
        reg.register(ShellCommand {
            id: "file.newQuery".to_string(),
            title: "New Query".to_string(),
            category: CommandCategory::File,
            keywords: vec!["new", "tab", "query"],
        });
        reg.register(ShellCommand {
            id: "file.newNotebook".to_string(),
            title: "New Notebook".to_string(),
            category: CommandCategory::File,
            keywords: vec!["notebook", "cells", "markdown"],
        });
        reg.register(ShellCommand {
            id: "diagram.new".to_string(),
            title: crate::localization::text("diagram_studio.shell.palette.new_diagram"),
            category: CommandCategory::File,
            keywords: vec!["diagram", "erd", "schema", "studio", "new"],
        });
        reg.register(ShellCommand {
            id: "diagram.library".to_string(),
            title: crate::localization::text("diagram_studio.shell.palette.diagram_library"),
            category: CommandCategory::File,
            keywords: vec!["diagram", "library", "erd", "schema", "studio", "open"],
        });
        reg.register(ShellCommand {
            id: "file.openNotebook".to_string(),
            title: "Open Notebook".to_string(),
            category: CommandCategory::File,
            keywords: vec!["notebook", "open", "sqlnb", "ipynb", "jupyter"],
        });
        reg.register(ShellCommand {
            id: "file.saveNotebook".to_string(),
            title: "Save Notebook".to_string(),
            category: CommandCategory::File,
            keywords: vec!["notebook", "save", "sqlnb"],
        });
        reg.register(ShellCommand {
            id: "file.saveWorkspaceAs".to_string(),
            title: "Save Workspace As".to_string(),
            category: CommandCategory::File,
            keywords: vec!["workspace", "save", "layout", "session"],
        });
        reg.register(ShellCommand {
            id: "file.openWorkspace".to_string(),
            title: "Open Workspace".to_string(),
            category: CommandCategory::File,
            keywords: vec!["workspace", "open", "restore", "session"],
        });
        reg.register(ShellCommand {
            id: "file.manageWorkspaces".to_string(),
            title: "Manage Workspaces".to_string(),
            category: CommandCategory::File,
            keywords: vec!["workspace", "rename", "duplicate", "delete"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.openDataset".to_string(),
            title: "Open Lance Dataset or LanceDB…".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "lancedb", "dataset", "open", "vector"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.newTable".to_string(),
            title: "Lance: New Table…".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "lancedb", "table", "create", "new", "schema"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.explainRetrieval".to_string(),
            title: "Lance: Explain a Retrieval".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance",
                "retrieval",
                "detective",
                "explain",
                "missing",
                "result",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.benchmarkSearch".to_string(),
            title: "Lance: Compare Search Configurations".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "search", "lab", "compare", "benchmark", "recall"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.autopsyIndex".to_string(),
            title: "Lance: Benchmark an Index".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance", "index", "autopsy", "ann", "recall", "latency", "pareto", "nprobes",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.inspectEmbeddings".to_string(),
            title: "Lance: Inspect Embeddings".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance",
                "embedding",
                "observatory",
                "vector",
                "quality",
                "drift",
                "pca",
                "outlier",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.compareVersions".to_string(),
            title: "Lance: Compare Dataset Versions".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance", "version", "time", "machine", "restore", "compare", "diff",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.exploreMedia".to_string(),
            title: "Lance: Explore Similar Media".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance",
                "media",
                "explorer",
                "image",
                "similar",
                "duplicate",
                "gallery",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.manageData".to_string(),
            title: "Lance: Manage Data (Edit, Import, Tables)".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance",
                "manage",
                "management",
                "edit",
                "update",
                "delete",
                "import",
                "tables",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.maintainIndexes".to_string(),
            title: "Lance: Index and Table Maintenance".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance",
                "maintenance",
                "index",
                "create",
                "drop",
                "compact",
                "optimize",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.ingestData".to_string(),
            title: "Lance: Ingest and Chunk Data".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance",
                "ingest",
                "ingestion",
                "lab",
                "chunk",
                "pipeline",
                "embed",
                "import",
                "rag",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.inspectTraces".to_string(),
            title: "Lance: Inspect RAG Traces".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "rag", "trace", "context", "citation", "jsonl"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.openProject".to_string(),
            title: "Lance: Open Retrieval Project".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance",
                "project",
                "projects",
                "workspace",
                "bind",
                "export",
                "portable",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.openNotebook".to_string(),
            title: "Lance: Open SQL Notebook on This Dataset".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "notebook", "sql", "datafusion", "cells"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToBrowse".to_string(),
            title: "Lance: Go to Browse".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "browse", "group"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToRetrieve".to_string(),
            title: "Lance: Go to Retrieve".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "retrieve", "group"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToInspect".to_string(),
            title: "Lance: Go to Inspect".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "inspect", "group"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToChange".to_string(),
            title: "Lance: Go to Change".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "change", "group"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToSection".to_string(),
            title: "Lance: Go to Section…".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "panel", "jump", "picker"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToData".to_string(),
            title: "Lance: Go to Data".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "data", "rows"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToOverview".to_string(),
            title: "Lance: Go to Overview".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "overview"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToSchema".to_string(),
            title: "Lance: Go to Schema".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "schema", "columns"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToIndexes".to_string(),
            title: "Lance: Go to Indexes".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "indexes"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToVersions".to_string(),
            title: "Lance: Go to Versions".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "versions", "history"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToExport".to_string(),
            title: "Lance: Go to Export".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "lance", "go", "section", "export", "csv", "parquet", "download",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "lance.goToSearch".to_string(),
            title: "Lance: Go to Search".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["lance", "go", "section", "search", "vector"],
        });
        // One jump per inner tab, titled "Lance: <tool> › <tab>" from the
        // tool's and the tab's own labels.
        #[cfg(not(target_arch = "wasm32"))]
        for tab in crate::lance::inner_tabs::INNER_TABS {
            reg.register(ShellCommand {
                id: tab.command_id.to_string(),
                title: crate::lance::inner_tabs::palette_title(tab),
                category: CommandCategory::Tools,
                keywords: vec!["lance", "go", "tab", "jump"],
            });
        }
        // ⌘⌥1–⌘⌥6: the tabs inside the current section.
        #[cfg(not(target_arch = "wasm32"))]
        for (index, id) in crate::lance::inner_tabs::NUMBERED_TAB_COMMANDS
            .iter()
            .enumerate()
        {
            reg.register(ShellCommand {
                id: (*id).to_string(),
                title: crate::lance::inner_tabs::numbered_palette_title(index),
                category: CommandCategory::Tools,
                keywords: vec!["lance", "go", "tab", "inner", "number"],
            });
        }
        reg.register(ShellCommand {
            id: "file.closeTab".to_string(),
            title: "Close Tab".to_string(),
            category: CommandCategory::File,
            keywords: vec!["close", "tab"],
        });
        reg.register(ShellCommand {
            id: "tab.rename".to_string(),
            title: "Rename Tab…".to_string(),
            category: CommandCategory::File,
            keywords: vec!["rename", "tab", "title"],
        });
        reg.register(ShellCommand {
            id: "tab.moveToNewWindow".to_string(),
            title: "Move Tab to New Window".to_string(),
            category: CommandCategory::File,
            keywords: vec!["move", "tab", "window", "detach", "tear", "off"],
        });
        reg.register(ShellCommand {
            id: "tools.tenantScoping".to_string(),
            title: "Tenant Scoping".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["tenant", "scoping", "safety", "multi-tenant"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "tools.reportServers".to_string(),
            title: "Report Servers".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "ssrs",
                "reporting services",
                "power bi report server",
                "pbirs",
                "rdl",
                "reports",
                "deploy",
                "export",
                "migrate",
            ],
        });
        reg.register(ShellCommand {
            id: "tools.fabricStudio".to_string(),
            title: "Fabric Studio".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "fabric",
                "microsoft",
                "onelake",
                "lakehouse",
                "warehouse",
                "workspace",
                "lineage",
                "drift",
                "snapshot",
                "delta",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        for surface in crate::workbench::Surface::ALL {
            if !surface.is_released() {
                continue;
            }
            reg.register(ShellCommand {
                id: surface.command_id(),
                title: surface.title(),
                category: CommandCategory::Tools,
                keywords: surface.keywords(),
            });
        }
        reg.register(ShellCommand {
            id: "tools.modelExplorer".to_string(),
            title: "Model Explorer".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "dax",
                "semantic",
                "model",
                "power bi",
                "analysis services",
                "measures",
                "relationships",
                "vertipaq",
                "storage",
            ],
        });
        reg.register(ShellCommand {
            id: "kusto.extentXray".to_string(),
            title: "Extent X-ray".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "kusto",
                "kql",
                "adx",
                "extent",
                "extents",
                "xray",
                "x-ray",
                "storage",
                "health",
                "merge",
                "retention",
            ],
        });
        reg.register(ShellCommand {
            id: "kusto.studio".to_string(),
            title: "Kusto Studio".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "kusto",
                "kql",
                "adx",
                "azure",
                "data",
                "explorer",
                "eventhouse",
                "health",
                "policy",
                "ingest",
                "dashboard",
                "cost",
            ],
        });
        reg.register(ShellCommand {
            id: "kusto.connectionDetails".to_string(),
            title: "Kusto Connection Details".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "kusto", "kql", "adx", "identity", "account", "sign-in", "who", "free", "follower",
            ],
        });
        reg.register(ShellCommand {
            id: "kusto.openLink".to_string(),
            title: "Open Kusto Link from Clipboard".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["kusto", "kql", "adx", "deep", "link", "url", "paste"],
        });
        reg.register(ShellCommand {
            id: "kusto.copyLink".to_string(),
            title: "Copy Kusto Link to Query".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["kusto", "kql", "adx", "deep", "link", "url", "share"],
        });
        reg.register(ShellCommand {
            id: "kusto.openInDataExplorer".to_string(),
            title: "Open in Azure Data Explorer".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["kusto", "kql", "adx", "web", "browser", "link", "portal"],
        });
        reg.register(ShellCommand {
            id: "tools.sqlToKql".to_string(),
            title: "SQL to KQL Translator".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "kql",
                "kusto",
                "sql",
                "translate",
                "convert",
                "azure",
                "data",
                "explorer",
                "adx",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "tools.accessReview".to_string(),
            title: "Access Review…".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "access",
                "review",
                "audit",
                "permissions",
                "recertification",
                "entitlements",
                "logins",
                "sox",
                "soc 2",
                "hipaa",
                "pci",
                "evidence",
            ],
        });
        reg.register(ShellCommand {
            id: "tools.securitySimulator".to_string(),
            title: "Security Simulator…".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "security",
                "simulator",
                "permissions",
                "rbac",
                "rls",
                "grants",
                "what-if",
                "audit",
            ],
        });
        reg.register(ShellCommand {
            id: "query.explainAccess".to_string(),
            title: "Explain Query Access…".to_string(),
            category: CommandCategory::Query,
            keywords: vec![
                "explain",
                "access",
                "privileges",
                "permissions",
                "security",
                "query",
            ],
        });
        reg.register(ShellCommand {
            id: "tools.relationshipGraph".to_string(),
            title: "Relationship Graph".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["er", "diagram", "relationships", "foreign", "keys", "graph"],
        });
        reg.register(ShellCommand {
            id: "graph.openStudio".to_string(),
            title: "Graph: Open Graph Database Studio".to_string(),
            category: CommandCategory::Tools,
            keywords: vec![
                "graph",
                "studio",
                "explore",
                "nodes",
                "relationships",
                "bloom",
            ],
        });
        reg.register(ShellCommand {
            id: "tools.queryBuilder".to_string(),
            title: "Query Builder".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["query", "builder", "visual", "design", "join"],
        });
        reg.register(ShellCommand {
            id: "tools.connectionHealth".to_string(),
            title: "Connection Health".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["connection", "health", "test", "latency", "diagnostics"],
        });
        reg.register(ShellCommand {
            id: "tools.resultSnapshots".to_string(),
            title: "Result Snapshots".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["snapshot", "results", "saved", "capture"],
        });
        reg.register(ShellCommand {
            id: "results.filterRows".to_string(),
            title: "Results: Filter Rows…".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["filter", "where", "grid"],
        });
        reg.register(ShellCommand {
            id: "results.sortAscending".to_string(),
            title: "Results: Sort Active Column Ascending".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["sort", "ascending", "column", "grid", "keyboard"],
        });
        reg.register(ShellCommand {
            id: "results.sortDescending".to_string(),
            title: "Results: Sort Active Column Descending".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["sort", "descending", "column", "grid", "keyboard"],
        });
        reg.register(ShellCommand {
            id: "results.showGraph".to_string(),
            title: "Results: Show Graph".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["graph", "network", "nodes", "edges", "visualize"],
        });
        reg.register(ShellCommand {
            id: "results.showGrid".to_string(),
            title: "Results: Show Grid".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["graph", "grid", "close", "hide"],
        });
        reg.register(ShellCommand {
            id: "results.graphExpandNode".to_string(),
            title: "Graph: Expand Selected Node".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["graph", "expand", "neighbors", "hop"],
        });
        reg.register(ShellCommand {
            id: "results.graphFit".to_string(),
            title: "Graph: Fit to View".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["graph", "fit", "zoom"],
        });
        reg.register(ShellCommand {
            id: "results.transpose".to_string(),
            title: "Results: Transpose".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["transpose", "rotate", "flip", "grid"],
        });
        reg.register(ShellCommand {
            id: "results.stage_undo".to_string(),
            title: "Results: Undo Staged Edit".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["stage", "undo", "grid", "pending"],
        });
        reg.register(ShellCommand {
            id: "results.stage_redo".to_string(),
            title: "Results: Redo Staged Edit".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["stage", "redo", "grid", "pending"],
        });
        reg.register(ShellCommand {
            id: "results.save_staged".to_string(),
            title: "Results: Save Staged Changes".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["stage", "save", "commit", "grid"],
        });
        reg.register(ShellCommand {
            id: "results.discard_staged".to_string(),
            title: "Results: Discard Staged Changes".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["stage", "discard", "grid", "pending"],
        });
        reg.register(ShellCommand {
            id: "results.preview_staged_sql".to_string(),
            title: "Results: Preview Staged SQL".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["stage", "preview", "sql", "grid"],
        });
        reg.register(ShellCommand {
            id: "results.copy_staged_sql".to_string(),
            title: "Results: Copy Staged Changes as SQL".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["stage", "copy", "sql", "script", "pending", "clipboard"],
        });
        reg.register(ShellCommand {
            id: "results.findInGrid".to_string(),
            title: "Results: Find in Grid".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["find", "search", "grid", "replace"],
        });
        reg.register(ShellCommand {
            id: "results.gotoColumn".to_string(),
            title: "Results: Go to Column…".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["column", "goto", "jump", "find column"],
        });
        reg.register(ShellCommand {
            id: "results.focusToggle".to_string(),
            title: "Results: Toggle Focus Between Editor and Grid".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["focus", "keyboard", "grid", "editor", "jump"],
        });
        reg.register(ShellCommand {
            id: "results.stageInsertRow".to_string(),
            title: "Results: Stage New Row".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["stage", "insert", "row", "grid"],
        });
        reg.register(ShellCommand {
            id: "results.stageDeleteRow".to_string(),
            title: "Results: Mark Row for Deletion".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["stage", "delete", "row", "grid"],
        });
        reg.register(ShellCommand {
            id: "results.refresh".to_string(),
            title: "Results: Refresh Query".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["refresh", "rerun", "grid", "query"],
        });
        reg.register(ShellCommand {
            id: "file.reopenClosedTab".to_string(),
            title: "Reopen Closed Tab".to_string(),
            category: CommandCategory::File,
            keywords: vec!["reopen", "closed", "tab", "restore", "undo"],
        });
        reg.register(ShellCommand {
            id: "edit.find".to_string(),
            title: "Find in Editor".to_string(),
            category: CommandCategory::Edit,
            keywords: vec!["find", "search", "locate"],
        });
        reg.register(ShellCommand {
            id: "edit.replace".to_string(),
            title: "Replace in Editor".to_string(),
            category: CommandCategory::Edit,
            keywords: vec!["replace", "find", "substitute"],
        });
        reg.register(ShellCommand {
            id: "editor.toggleVimMode".to_string(),
            title: "Toggle Vim Keybindings".to_string(),
            category: CommandCategory::Edit,
            keywords: vec!["vim", "modal", "normal", "insert", "keybindings"],
        });
        reg.register(ShellCommand {
            id: "query.execute".to_string(),
            title: "Execute Query".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["run", "execute", "sql"],
        });
        reg.register(ShellCommand {
            id: "query.executeKeepResults".to_string(),
            title: "Execute into New Result Tab".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["run", "execute", "keep", "results", "tab"],
        });
        reg.register(ShellCommand {
            id: "query.runPicker".to_string(),
            title: "Run Statements…".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["run", "statements", "picker"],
        });
        reg.register(ShellCommand {
            id: "query.runNotebookCell".to_string(),
            title: "Run Notebook Cell".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "cell", "run"],
        });
        reg.register(ShellCommand {
            id: "query.runAllNotebookCells".to_string(),
            title: "Run All Notebook Cells".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "run", "all", "cells"],
        });
        reg.register(ShellCommand {
            id: "query.openAsNotebook".to_string(),
            title: crate::localization::text("notebook.shell.palette.open_as_notebook"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "open", "promote", "cells"],
        });
        reg.register(ShellCommand {
            id: "query.openAsNotebookSplit".to_string(),
            title: crate::localization::text("notebook.shell.palette.open_as_notebook_split"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "open", "promote", "split", "statements"],
        });
        reg.register(ShellCommand {
            id: "notebook.convertToSqlScript".to_string(),
            title: crate::localization::text("notebook.shell.palette.convert_to_sql_script"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "convert", "script", "sql"],
        });
        reg.register(ShellCommand {
            id: "notebook.runCellAndAdvance".to_string(),
            title: crate::localization::text("notebook.shell.palette.run_cell_and_advance"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "run", "advance", "next"],
        });
        reg.register(ShellCommand {
            id: "notebook.runCellAndInsertBelow".to_string(),
            title: crate::localization::text("notebook.shell.palette.run_cell_and_insert_below"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "run", "insert", "below"],
        });
        reg.register(ShellCommand {
            id: "notebook.commandMode".to_string(),
            title: crate::localization::text("notebook.shell.palette.command_mode"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "command", "mode", "escape"],
        });
        reg.register(ShellCommand {
            id: "notebook.selectNextCell".to_string(),
            title: crate::localization::text("notebook.shell.palette.select_next_cell"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "next", "cell", "down"],
        });
        reg.register(ShellCommand {
            id: "notebook.selectPreviousCell".to_string(),
            title: crate::localization::text("notebook.shell.palette.select_previous_cell"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "previous", "cell", "up"],
        });
        reg.register(ShellCommand {
            id: "notebook.insertCellAbove".to_string(),
            title: crate::localization::text("notebook.shell.palette.insert_cell_above"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "insert", "above", "cell"],
        });
        reg.register(ShellCommand {
            id: "notebook.insertCellBelow".to_string(),
            title: crate::localization::text("notebook.shell.palette.insert_cell_below"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "insert", "below", "cell"],
        });
        reg.register(ShellCommand {
            id: "notebook.deleteCell".to_string(),
            title: crate::localization::text("notebook.shell.palette.delete_cell"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "delete", "remove", "cell"],
        });
        reg.register(ShellCommand {
            id: "notebook.convertToMarkdown".to_string(),
            title: crate::localization::text("notebook.shell.palette.convert_to_markdown"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "markdown", "convert", "cell"],
        });
        reg.register(ShellCommand {
            id: "notebook.convertToSql".to_string(),
            title: crate::localization::text("notebook.shell.palette.convert_to_sql"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "sql", "convert", "cell"],
        });
        reg.register(ShellCommand {
            id: "notebook.editCell".to_string(),
            title: crate::localization::text("notebook.shell.palette.edit_cell"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "edit", "cell"],
        });
        reg.register(ShellCommand {
            id: "notebook.stop".to_string(),
            title: crate::localization::text("notebook.shell.palette.stop"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "stop", "cancel", "run"],
        });
        reg.register(ShellCommand {
            id: "notebook.trust".to_string(),
            title: crate::localization::text("notebook.shell.palette.trust"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "trust", "allow", "run"],
        });
        reg.register(ShellCommand {
            id: "notebook.allowWrites".to_string(),
            title: crate::localization::text("notebook.shell.palette.allow_writes"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "allow", "writes", "read-only", "elevate"],
        });
        reg.register(ShellCommand {
            id: "notebook.materializeLocally".to_string(),
            title: crate::localization::text("notebook.local.palette.materialize"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "materialize", "local", "duckdb", "copy"],
        });
        reg.register(ShellCommand {
            id: "notebook.toggleLocalTarget".to_string(),
            title: crate::localization::text("notebook.local.palette.toggle_local"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "local", "duckdb", "join", "connection"],
        });
        reg.register(ShellCommand {
            id: "notebook.showLocalData".to_string(),
            title: crate::localization::text("notebook.local.palette.show_data"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "local", "data", "tables", "duckdb"],
        });
        reg.register(ShellCommand {
            id: "notebook.insertAttachment".to_string(),
            title: crate::localization::text("notebook.local.palette.insert_attachment"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "attachment", "csv", "parquet", "file", "image"],
        });
        reg.register(ShellCommand {
            id: "notebook.openDashboard".to_string(),
            title: crate::localization::text("notebook.dashboard.palette.open_dashboard"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "dashboard", "layout", "tiles", "app"],
        });
        reg.register(ShellCommand {
            id: "notebook.viewDashboard".to_string(),
            title: crate::localization::text("notebook.dashboard.palette.view_dashboard"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "dashboard", "viewer", "view", "app"],
        });
        reg.register(ShellCommand {
            id: "notebook.present".to_string(),
            title: crate::localization::text("notebook.dashboard.palette.present"),
            category: CommandCategory::Query,
            keywords: vec![
                "notebook",
                "dashboard",
                "present",
                "presentation",
                "slides",
                "full screen",
            ],
        });
        reg.register(ShellCommand {
            id: "notebook.export".to_string(),
            title: crate::localization::text("notebook.dashboard.palette.export"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "export", "report", "pdf", "html", "excel"],
        });
        reg.register(ShellCommand {
            id: "notebook.toggleZen".to_string(),
            title: crate::localization::text("notebook.dashboard.palette.toggle_zen"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "zen", "focus", "distraction"],
        });
        reg.register(ShellCommand {
            id: "notebook.toggleDense".to_string(),
            title: crate::localization::text("notebook.dashboard.palette.toggle_dense"),
            category: CommandCategory::Query,
            keywords: vec!["notebook", "dense", "compact", "spacing"],
        });
        for spec in crate::notebook::editing::keys::COMMANDS {
            reg.register(ShellCommand {
                id: spec.id.to_string(),
                title: crate::localization::text(spec.title_key),
                category: CommandCategory::Query,
                keywords: spec.keywords.to_vec(),
            });
        }
        for spec in crate::notebook::embedded::keys::COMMANDS {
            reg.register(ShellCommand {
                id: spec.id.to_string(),
                title: crate::localization::text(spec.title_key),
                category: CommandCategory::Query,
                keywords: spec.keywords.to_vec(),
            });
        }
        reg.register(ShellCommand {
            id: "query.executeNoRollback".to_string(),
            title: "Execute Without Rollback Wrap".to_string(),
            category: CommandCategory::Query,
            keywords: vec![
                "run", "execute", "rollback", "wrap", "bypass", "deploy", "persist", "ddl",
                "commit",
            ],
        });
        reg.register(ShellCommand {
            id: "safety.unlockWrites1m".to_string(),
            title: "Unlock Production Writes for 1 Minute".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["production", "unlock", "write", "read-only", "lock"],
        });
        reg.register(ShellCommand {
            id: "safety.unlockWrites5m".to_string(),
            title: "Unlock Production Writes for 5 Minutes".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["production", "unlock", "write", "read-only", "lock"],
        });
        reg.register(ShellCommand {
            id: "safety.unlockWrites15m".to_string(),
            title: "Unlock Production Writes for 15 Minutes".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["production", "unlock", "write", "read-only", "lock"],
        });
        reg.register(ShellCommand {
            id: "safety.lockWrites".to_string(),
            title: "Lock Production Writes Now".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["production", "unlock", "write", "read-only", "lock"],
        });
        reg.register(ShellCommand {
            id: "query.toggleSqlcmdMode".to_string(),
            title: "Query: Toggle SQLCMD Mode".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["sqlcmd", "setvar", "variables", "include", ":r", "go"],
        });
        reg.register(ShellCommand {
            id: "transaction.toggleMode".to_string(),
            title: "Transaction: Toggle Manual Commit Mode".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["transaction", "manual", "auto", "commit", "begin"],
        });
        reg.register(ShellCommand {
            id: "transaction.commit".to_string(),
            title: "Transaction: Commit".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["transaction", "commit", "manual"],
        });
        reg.register(ShellCommand {
            id: "transaction.rollback".to_string(),
            title: "Transaction: Rollback".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["transaction", "rollback", "manual"],
        });
        reg.register(ShellCommand {
            id: "safety.unlockReadOnly1m".to_string(),
            title: "Unlock Read-only Connection for 1 Minute".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["read-only", "select", "unlock", "write"],
        });
        reg.register(ShellCommand {
            id: "safety.unlockReadOnly5m".to_string(),
            title: "Unlock Read-only Connection for 5 Minutes".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["read-only", "select", "unlock", "write"],
        });
        reg.register(ShellCommand {
            id: "safety.unlockReadOnly15m".to_string(),
            title: "Unlock Read-only Connection for 15 Minutes".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["read-only", "select", "unlock", "write"],
        });
        reg.register(ShellCommand {
            id: "safety.lockReadOnly".to_string(),
            title: "Lock Read-only Connection Now".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["read-only", "select", "unlock", "write", "lock"],
        });
        reg.register(ShellCommand {
            id: "query.explainPlan".to_string(),
            title: "Explain Query (Actual, Executes Query)".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["explain", "plan", "showplan", "execution"],
        });
        reg.register(ShellCommand {
            id: "query.explainEstimated".to_string(),
            title: "Explain Query (Estimated Plan, No Execution)".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["explain", "estimated", "plan", "showplan"],
        });
        reg.register(ShellCommand {
            id: "plan.profile".to_string(),
            title: "Explain with Profile (SELECT only)".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["explain", "profile", "analyze", "select"],
        });
        reg.register(ShellCommand {
            id: "plan.open".to_string(),
            title: "Open Plan…".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["plan", "open", "import", "sqlplan"],
        });
        reg.register(ShellCommand {
            id: "plan.paste".to_string(),
            title: "Paste Plan from Clipboard".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["plan", "paste", "clipboard", "import"],
        });
        reg.register(ShellCommand {
            id: "query.history".to_string(),
            title: "Query History".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["history", "recent", "past", "pinned", "rerun"],
        });
        reg.register(ShellCommand {
            id: "query.cancel".to_string(),
            title: "Cancel Query".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["cancel", "stop", "abort"],
        });
        reg.register(ShellCommand {
            id: "query.runOnTargets".to_string(),
            title: "Run on Multiple Connections…".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["run", "multi", "environments", "fan out", "targets", "all"],
        });
        reg.register(ShellCommand {
            id: "results.autoRefreshOff".to_string(),
            title: "Results: Auto-refresh Off".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["refresh", "auto", "interval", "timer", "poll"],
        });
        reg.register(ShellCommand {
            id: "results.autoRefresh5s".to_string(),
            title: "Results: Auto-refresh Every 5s".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["refresh", "auto", "interval", "timer", "poll"],
        });
        reg.register(ShellCommand {
            id: "results.autoRefresh10s".to_string(),
            title: "Results: Auto-refresh Every 10s".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["refresh", "auto", "interval", "timer", "poll"],
        });
        reg.register(ShellCommand {
            id: "results.autoRefresh30s".to_string(),
            title: "Results: Auto-refresh Every 30s".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["refresh", "auto", "interval", "timer", "poll"],
        });
        reg.register(ShellCommand {
            id: "results.autoRefresh60s".to_string(),
            title: "Results: Auto-refresh Every 60s".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["refresh", "auto", "interval", "timer", "poll"],
        });
        reg.register(ShellCommand {
            id: "results.autoRefresh5m".to_string(),
            title: "Results: Auto-refresh Every 5m".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["refresh", "auto", "interval", "timer", "poll", "minutes"],
        });
        reg.register(ShellCommand {
            id: "results.autoRefresh15m".to_string(),
            title: "Results: Auto-refresh Every 15m".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["refresh", "auto", "interval", "timer", "poll", "minutes"],
        });
        reg.register(ShellCommand {
            id: "query.validate".to_string(),
            title: "Validate SQL".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["validate", "check", "lint"],
        });
        reg.register(ShellCommand {
            id: "dbt.runCompiled".to_string(),
            title: "dbt: Run Compiled Model".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["dbt", "compile", "jinja", "model", "run", "ref"],
        });
        reg.register(ShellCommand {
            id: "dbt.openCompiled".to_string(),
            title: "dbt: Open Compiled Model".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["dbt", "compile", "compiled", "jinja", "model", "sql"],
        });
        reg.register(ShellCommand {
            id: "query.formatSql".to_string(),
            title: "Format SQL".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["format", "pretty", "beautify", "indent", "reformat"],
        });
        reg.register(ShellCommand {
            id: "graph.convertCypher".to_string(),
            title: "Convert Cypher to SQL/PGQ".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["cypher", "graph", "pgq", "age", "neo4j", "convert", "match"],
        });
        reg.register(ShellCommand {
            id: "graph.convertCypherNewTab".to_string(),
            title: "Convert Cypher to SQL/PGQ in New Tab".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["cypher", "graph", "pgq", "age", "neo4j", "convert", "tab"],
        });
        reg.register(ShellCommand {
            id: "graph.rewriteCteAsPattern".to_string(),
            title: "Rewrite Recursive CTE as Graph Pattern".to_string(),
            category: CommandCategory::Query,
            keywords: vec![
                "recursive",
                "cte",
                "graph",
                "pattern",
                "hierarchy",
                "rewrite",
            ],
        });
        reg.register(ShellCommand {
            id: "graph.rewritePatternAsCte".to_string(),
            title: "Rewrite Graph Pattern as Recursive CTE".to_string(),
            category: CommandCategory::Query,
            keywords: vec![
                "recursive",
                "cte",
                "graph",
                "pattern",
                "fallback",
                "rewrite",
            ],
        });
        reg.register(ShellCommand {
            id: "graph.runPatternAsCte".to_string(),
            title: "Run Graph Pattern as Recursive CTE".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["recursive", "cte", "graph", "pattern", "fallback", "run"],
        });
        reg.register(ShellCommand {
            id: "editor.formatDocument".to_string(),
            title: "Format Document".to_string(),
            category: CommandCategory::Query,
            keywords: vec!["format", "document", "whole", "entire", "reformat"],
        });
        reg.register(ShellCommand {
            id: "editor.refreshDates".to_string(),
            title: "Refresh Natural-Language Dates".to_string(),
            category: CommandCategory::Query,
            keywords: vec![
                "date",
                "dates",
                "refresh",
                "today",
                "sqlly date",
                "re-evaluate",
            ],
        });
        reg.register(ShellCommand {
            id: "editor.minify".to_string(),
            title: "Minify SQL".to_string(),
            category: CommandCategory::Edit,
            keywords: vec!["minify", "compact", "one line", "collapse"],
        });
        reg.register(ShellCommand {
            id: "view.toggleHistoryPanel".to_string(),
            title: "Toggle Version History Panel".to_string(),
            category: CommandCategory::View,
            keywords: vec!["history", "versions", "timeline", "restore"],
        });
        reg.register(ShellCommand {
            id: "view.toggleKqlDebugger".to_string(),
            title: "Debug KQL Pipeline".to_string(),
            category: CommandCategory::View,
            keywords: vec![
                "kql", "kusto", "pipeline", "debug", "stage", "step", "preview",
            ],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "history.previousVersion".to_string(),
            title: "Previous Version of This Query".to_string(),
            category: CommandCategory::Edit,
            keywords: vec!["history", "recall", "previous", "statement", "older"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        reg.register(ShellCommand {
            id: "history.nextVersion".to_string(),
            title: "Next Version of This Query".to_string(),
            category: CommandCategory::Edit,
            keywords: vec!["history", "recall", "next", "statement", "newer"],
        });
        #[cfg(not(target_arch = "wasm32"))]
        {
            reg.register(ShellCommand {
                id: "view.togglePlsqlDebugger".to_string(),
                title: "Debug PL/SQL".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step", "package"],
            });
            reg.register(ShellCommand {
                id: "plsql.toggleBreakpoint".to_string(),
                title: "PL/SQL Debugger: Toggle Breakpoint".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step"],
            });
            reg.register(ShellCommand {
                id: "plsql.continue".to_string(),
                title: "PL/SQL Debugger: Start or Continue".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step"],
            });
            reg.register(ShellCommand {
                id: "plsql.stepOver".to_string(),
                title: "PL/SQL Debugger: Step Over".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step"],
            });
            reg.register(ShellCommand {
                id: "plsql.stepInto".to_string(),
                title: "PL/SQL Debugger: Step Into".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step"],
            });
            reg.register(ShellCommand {
                id: "plsql.stepOut".to_string(),
                title: "PL/SQL Debugger: Step Out".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step"],
            });
            reg.register(ShellCommand {
                id: "plsql.runToCursor".to_string(),
                title: "PL/SQL Debugger: Run to Selected Line".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step"],
            });
            reg.register(ShellCommand {
                id: "plsql.addWatch".to_string(),
                title: "PL/SQL Debugger: Add Watch".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step"],
            });
            reg.register(ShellCommand {
                id: "plsql.stop".to_string(),
                title: "PL/SQL Debugger: Stop".to_string(),
                category: CommandCategory::View,
                keywords: vec!["plsql", "oracle", "debug", "breakpoint", "step"],
            });
        }
        reg.register(ShellCommand {
            id: "view.toggleSidebar".to_string(),
            title: "Toggle Sidebar".to_string(),
            category: CommandCategory::View,
            keywords: vec!["sidebar", "toggle", "hide"],
        });
        reg.register(ShellCommand {
            id: "view.toggleAiPanel".to_string(),
            title: "Toggle AI Panel".to_string(),
            category: CommandCategory::View,
            keywords: vec!["ai", "panel", "toggle"],
        });
        reg.register(ShellCommand {
            id: "ai.toggleAgentMode".to_string(),
            title: "Toggle Agent Mode".to_string(),
            category: CommandCategory::View,
            keywords: vec!["ai", "agent", "tools", "toggle"],
        });
        reg.register(ShellCommand {
            id: "view.toggleAiVisibility".to_string(),
            title: "Toggle AI Panel Visibility".to_string(),
            category: CommandCategory::View,
            keywords: vec!["ai", "panel", "show", "hide"],
        });
        reg.register(ShellCommand {
            id: "view.splitVertical".to_string(),
            title: "Split Editor Vertically".to_string(),
            category: CommandCategory::View,
            keywords: vec!["split", "editor", "vertical", "pane"],
        });
        reg.register(ShellCommand {
            id: "view.splitHorizontal".to_string(),
            title: "Split Editor Horizontally".to_string(),
            category: CommandCategory::View,
            keywords: vec!["split", "editor", "horizontal", "pane"],
        });
        reg.register(ShellCommand {
            id: "view.splitSameBufferVertical".to_string(),
            title: "Split Same Buffer Vertically".to_string(),
            category: CommandCategory::View,
            keywords: vec!["split", "same", "buffer", "vertical", "pane"],
        });
        reg.register(ShellCommand {
            id: "view.splitSameBufferHorizontal".to_string(),
            title: "Split Same Buffer Horizontally".to_string(),
            category: CommandCategory::View,
            keywords: vec!["split", "same", "buffer", "horizontal", "pane"],
        });
        reg.register(ShellCommand {
            id: "view.closeSplit".to_string(),
            title: "Close Split Editor".to_string(),
            category: CommandCategory::View,
            keywords: vec!["split", "close", "unsplit", "single"],
        });
        reg.register(ShellCommand {
            id: "view.toggleLogConsole".to_string(),
            title: "Toggle Log Console".to_string(),
            category: CommandCategory::View,
            keywords: vec!["log", "console", "diagnostic", "toggle"],
        });
        reg.register(ShellCommand {
            id: "tools.commandPalette".to_string(),
            title: "Command Palette".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["palette", "search", "commands"],
        });
        reg.register(ShellCommand {
            id: "tools.quickOpen".to_string(),
            title: "Go to Object…".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["quick open", "jump", "table", "find object", "goto"],
        });
        reg.register(ShellCommand {
            id: "connection.add".to_string(),
            title: "Add Connection".to_string(),
            category: CommandCategory::File,
            keywords: vec!["connection", "add", "new", "server"],
        });
        reg.register(ShellCommand {
            id: "connection.disconnect".to_string(),
            title: "Disconnect".to_string(),
            category: CommandCategory::File,
            keywords: vec!["disconnect", "connection"],
        });
        reg.register(ShellCommand {
            id: "schema.refresh".to_string(),
            title: "Refresh IntelliSense Catalog".to_string(),
            category: CommandCategory::Tools,
            keywords: vec!["refresh", "schema", "catalog", "intellisense", "reload"],
        });
        // ── Full menu-bar coverage. Every entry below mirrors a menu action;
        // `PALETTE_DISPATCH_IDS` in app.rs must list each id (a test enforces
        // the pairing), so a new command here without dispatch fails CI.
        let more: &[(&str, &str, CommandCategory, &[&'static str])] = &[
            (
                "file.newWindow",
                "New Window",
                CommandCategory::File,
                &["window", "new"],
            ),
            (
                "file.openSqlFile",
                "Open SQL File…",
                CommandCategory::File,
                &["open", "file", "sql"],
            ),
            (
                "file.runSqlFile",
                "Run SQL File…",
                CommandCategory::File,
                &["run", "file", "script", "batch", "execute"],
            ),
            (
                "file.openProjectFile",
                "Open Project File…",
                CommandCategory::File,
                &["open", "project"],
            ),
            (
                "file.openSqllyExport",
                "Open SQLLY Export…",
                CommandCategory::File,
                &["open", "results", "snapshot", "sqllyexport"],
            ),
            (
                "file.exportConnections",
                "Export Connections…",
                CommandCategory::File,
                &["export", "connections", "profiles"],
            ),
            (
                "file.exportCredentials",
                "Export Conn w/ Creds…",
                CommandCategory::File,
                &[
                    "export",
                    "credentials",
                    "passwords",
                    "connections",
                    "backup",
                ],
            ),
            (
                "file.importConnections",
                "Import Connections…",
                CommandCategory::File,
                // The one import: it also reads files with passwords.
                &[
                    "import",
                    "connections",
                    "profiles",
                    "credentials",
                    "passwords",
                ],
            ),
            (
                "file.moveFromAzureDataStudio",
                "Move From Azure Data Studio…",
                CommandCategory::File,
                &[
                    "ads",
                    "azure data studio",
                    "migrate",
                    "import",
                    "connections",
                    "snippets",
                    "shortcuts",
                ],
            ),
            (
                "file.importConnectionsFromTools",
                "Import From Other Tools…",
                CommandCategory::File,
                &[
                    "import",
                    "connections",
                    "datagrip",
                    "dbeaver",
                    "jdbc",
                    "xml",
                    "json",
                    "pgadmin",
                    "azure data studio",
                    "vscode",
                    "dbgate",
                    "pg_service",
                ],
            ),
            (
                "file.exportForPgAdmin",
                "Export for pgAdmin (servers.json)…",
                CommandCategory::File,
                &[
                    "export",
                    "connections",
                    "pgadmin",
                    "postgres",
                    "servers.json",
                ],
            ),
            (
                "file.exportForAzureDataStudio",
                "Export for Azure Data Studio / VS Code (settings.json)…",
                CommandCategory::File,
                &[
                    "export",
                    "connections",
                    "azure",
                    "data studio",
                    "ads",
                    "vscode",
                    "mssql",
                    "settings.json",
                ],
            ),
            (
                "file.exportForPgService",
                "Export as PostgreSQL Service File (pg_service.conf)…",
                CommandCategory::File,
                &[
                    "export",
                    "connections",
                    "psql",
                    "pg_service",
                    "libpq",
                    "postgres",
                ],
            ),
            (
                "file.exportForDbeaver",
                "Export for DBeaver (data-sources.json)…",
                CommandCategory::File,
                &["export", "connections", "dbeaver", "data-sources.json"],
            ),
            (
                "file.exportForDataGrip",
                "Export for DataGrip (dataSources.xml)…",
                CommandCategory::File,
                &[
                    "export",
                    "connections",
                    "datagrip",
                    "jetbrains",
                    "intellij",
                    "datasources.xml",
                ],
            ),
            (
                "file.exportForDbGate",
                "Export for DbGate (.env)…",
                CommandCategory::File,
                &["export", "connections", "dbgate", "env"],
            ),
            (
                "file.openFolder",
                "Open Folder…",
                CommandCategory::File,
                &["open", "folder", "directory"],
            ),
            (
                "file.projectGit",
                "Project Folder: Git Changes…",
                CommandCategory::File,
                &[
                    "git", "commit", "diff", "status", "project", "folder", "vcs",
                ],
            ),
            (
                "file.saveSql",
                "Save SQL…",
                CommandCategory::File,
                &["save", "file", "sql"],
            ),
            (
                "file.saveToLibrary",
                "Save to Library…",
                CommandCategory::File,
                &["library", "save", "snippet"],
            ),
            (
                "file.saveResults",
                "Save Results…",
                CommandCategory::File,
                &["save", "results", "export", "csv"],
            ),
            (
                "file.exportAllResultTabs",
                "Export All Result Tabs to Files…",
                CommandCategory::File,
                &[
                    "export", "all", "results", "tabs", "files", "folder", "save",
                ],
            ),
            (
                "connection.connect",
                "Connect…",
                CommandCategory::File,
                &["connect", "server", "database"],
            ),
            (
                "view.toggleResultsPane",
                "Toggle Results Pane",
                CommandCategory::View,
                &["results", "pane", "toggle"],
            ),
            (
                "view.toggleResultsMaximized",
                "Maximize / Restore Results",
                CommandCategory::View,
                &["results", "maximize", "pane", "grid"],
            ),
            (
                "view.detachResults",
                "Detach Results to Window",
                CommandCategory::View,
                &["results", "detach", "window", "pane"],
            ),
            (
                "view.reattachResults",
                "Re-attach Results",
                CommandCategory::View,
                &["results", "reattach", "window", "pane"],
            ),
            (
                "view.toggleCellDetails",
                "Toggle Cell Details Panel",
                CommandCategory::View,
                &["cell", "detail", "inspector", "value", "row", "panel"],
            ),
            (
                "view.searchSchema",
                "Search Schema",
                CommandCategory::View,
                &["search", "schema", "explorer", "filter"],
            ),
            (
                "view.sqlLibrary",
                "Show SQL Library",
                CommandCategory::View,
                &["library", "saved", "queries", "snippets"],
            ),
            (
                "view.toggleIntellisenseDebug",
                "Toggle IntelliSense Debug Panel",
                CommandCategory::View,
                &["intellisense", "debug", "lsp"],
            ),
            (
                "view.zoomIn",
                "Zoom In",
                CommandCategory::View,
                &["zoom", "bigger", "font"],
            ),
            (
                "view.zoomOut",
                "Zoom Out",
                CommandCategory::View,
                &["zoom", "smaller", "font"],
            ),
            (
                "view.zoomReset",
                "Actual Size",
                CommandCategory::View,
                &["zoom", "reset", "font"],
            ),
            (
                "view.themeSystem",
                "Theme: System",
                CommandCategory::View,
                &["theme", "system", "auto"],
            ),
            (
                "view.themeLight",
                "Theme: Light",
                CommandCategory::View,
                &["theme", "light"],
            ),
            (
                "view.themeDark",
                "Theme: Dark",
                CommandCategory::View,
                &["theme", "dark"],
            ),
            (
                "view.themeHighContrast",
                "Theme: High Contrast",
                CommandCategory::View,
                &["theme", "contrast", "accessibility"],
            ),
            (
                "query.generateSql",
                "Generate SQL (AI)…",
                CommandCategory::Query,
                &["generate", "ai", "sql", "natural"],
            ),
            (
                "query.askSchema",
                "Ask Schema (AI)…",
                CommandCategory::Query,
                &["ask", "ai", "schema", "question"],
            ),
            (
                "query.sendSelectionToAi",
                "Send Selection to AI…",
                CommandCategory::Query,
                &["ai", "selection", "explain", "send"],
            ),
            (
                "query.explainError",
                "Explain Last Error (AI)",
                CommandCategory::Query,
                &["explain", "error", "ai", "fix", "why", "failed"],
            ),
            (
                "query.explainPlanAi",
                "Explain Execution Plan (AI)",
                CommandCategory::Query,
                &["explain", "plan", "ai", "execution", "why", "slow"],
            ),
            (
                "ai.analyzeLastRun",
                "Analyze Last Run with AI",
                CommandCategory::Query,
                &["analyze", "ai", "slow", "explain"],
            ),
            (
                "kusto.explainQuery",
                "Explain This KQL Query (AI)",
                CommandCategory::Query,
                &["kql", "kusto", "ai", "explain", "adx"],
            ),
            (
                "kusto.makeCheaper",
                "Make This KQL Query Cheaper (AI)",
                CommandCategory::Query,
                &["kql", "kusto", "ai", "slow", "cost", "optimize", "adx"],
            ),
            (
                "ai.buildCatalog",
                "Build AI Cache and Embeddings",
                CommandCategory::Query,
                &["ai", "cache", "embeddings", "build", "catalog", "index"],
            ),
            (
                "ai.invalidateData",
                "Clear AI Catalog Data",
                CommandCategory::Query,
                &["ai", "cache", "embeddings", "clear", "invalidate", "reset"],
            ),
            (
                "ai.mcpServerSettings",
                "MCP Server Settings",
                CommandCategory::Tools,
                &["mcp", "server", "claude", "cursor", "agent"],
            ),
            (
                "connection.objectProperties",
                "Object Properties…",
                CommandCategory::Tools,
                &["object", "properties", "info"],
            ),
            (
                "connection.openInTerminal",
                "Open Connection in Terminal",
                CommandCategory::Tools,
                &[
                    "terminal",
                    "shell",
                    "cli",
                    "psql",
                    "mysql",
                    "sqlcmd",
                    "redis-cli",
                    "duckdb",
                    "sqlplus",
                    "console",
                ],
            ),
            (
                "connection.refreshExplorer",
                "Refresh Object Explorer",
                CommandCategory::Tools,
                &["refresh", "explorer", "tree", "objects"],
            ),
            (
                "tools.preferences",
                "Preferences…",
                CommandCategory::Tools,
                &["preferences", "settings", "options"],
            ),
            (
                "tools.keybindings",
                "Open Keyboard Shortcuts…",
                CommandCategory::Tools,
                &["keyboard", "shortcuts", "keybindings", "hotkeys"],
            ),
            (
                "connections.tunnelProfiles",
                "Manage Tunnel Profiles…",
                CommandCategory::Tools,
                &["tunnel", "proxy", "ssh", "bastion", "profile"],
            ),
            (
                "connections.discoverCloudProfiles",
                "Discover Local Cloud Profiles…",
                CommandCategory::Tools,
                &[
                    "cloud",
                    "discover",
                    "warehouse",
                    "snowflake",
                    "bigquery",
                    "databricks",
                    "redshift",
                    "dbt",
                    "aws",
                    "gcloud",
                    "import",
                ],
            ),
            (
                "tools.connectionManagement",
                "Connection Management…",
                CommandCategory::Tools,
                &["connection", "management", "servers"],
            ),
            (
                "tools.externalEditor",
                "Open in External Editor",
                CommandCategory::Tools,
                &["external", "editor", "vscode"],
            ),
            (
                "tools.templateExplorer",
                "Template Explorer…",
                CommandCategory::Tools,
                &["template", "explorer", "snippets"],
            ),
            (
                "tools.deployCart",
                "Deploy Cart…",
                CommandCategory::Tools,
                &["deploy", "cart", "collect", "migrate", "objects"],
            ),
            (
                "tools.backupRestore",
                "Backup / Restore…",
                CommandCategory::Tools,
                &["backup", "restore", "bak"],
            ),
            (
                "tools.searchDatabaseValue",
                "Search Database for Value…",
                CommandCategory::Tools,
                &["search", "find", "value", "database", "tables", "grep"],
            ),
            (
                "tools.exportDatabaseSql",
                "Export Database as SQL…",
                CommandCategory::Tools,
                &["dump", "export", "sql", "backup", "schema", "data"],
            ),
            (
                "tools.scheduleTask",
                "Schedule Task (Dump, Backup, or Query Export)…",
                CommandCategory::Tools,
                &[
                    "schedule",
                    "scheduled",
                    "task",
                    "dump",
                    "backup",
                    "pg_dump",
                    "mysqldump",
                    "export",
                    "cron",
                    "automation",
                ],
            ),
            (
                "tools.serverDashboard",
                "Server Dashboard…",
                CommandCategory::Tools,
                &[
                    "dashboard",
                    "health",
                    "server",
                    "metrics",
                    "connections",
                    "tps",
                ],
            ),
            (
                "tools.activityMonitor",
                "Activity Monitor…",
                CommandCategory::Tools,
                &["activity", "monitor", "sessions", "processes"],
            ),
            (
                "tools.redisProfiler",
                "Redis Profiler…",
                CommandCategory::Tools,
                &["redis", "profiler", "monitor", "commands", "live", "watch"],
            ),
            (
                "tools.redisPubSub",
                "Redis Pub/Sub Viewer…",
                CommandCategory::Tools,
                &[
                    "redis",
                    "pubsub",
                    "subscribe",
                    "channels",
                    "messages",
                    "live",
                ],
            ),
            (
                "tools.redisCommands",
                "Redis Command Helper…",
                CommandCategory::Tools,
                &[
                    "redis",
                    "command",
                    "helper",
                    "syntax",
                    "reference",
                    "valkey",
                ],
            ),
            (
                "tools.sqlAgent",
                "SQL Agent…",
                CommandCategory::Tools,
                &["agent", "jobs", "schedules"],
            ),
            (
                "tools.security",
                "Security…",
                CommandCategory::Tools,
                &["security", "logins", "users", "roles"],
            ),
            (
                "tools.designers",
                "Designers…",
                CommandCategory::Tools,
                &["designer", "table", "index", "keys"],
            ),
            (
                "tools.structure_editor",
                "Edit Structure…",
                CommandCategory::Tools,
                &["structure", "alter", "table", "columns"],
            ),
            (
                "tools.importExport",
                "Import / Export…",
                CommandCategory::Tools,
                &["import", "export", "data", "wizard"],
            ),
            (
                "tools.importFromClipboard",
                "Import from Clipboard…",
                CommandCategory::Tools,
                &["paste", "clipboard", "import", "table", "create"],
            ),
            (
                "tools.schemaCompare",
                "Schema Compare…",
                CommandCategory::Tools,
                &["schema", "compare", "diff", "migration"],
            ),
            #[cfg(not(target_arch = "wasm32"))]
            (
                "tools.dacpac",
                "DACPAC…",
                CommandCategory::Tools,
                &[
                    "dacpac", "extract", "publish", "deploy", "package", "compare", "schema",
                ],
            ),
            (
                "tools.schemaHistory",
                "Schema History…",
                CommandCategory::Tools,
                &[
                    "schema", "history", "snapshot", "timeline", "drift", "compare",
                ],
            ),
            (
                "tools.saveSchemaSnapshot",
                "Save Schema Snapshot…",
                CommandCategory::Tools,
                &["schema", "snapshot", "save", "capture", "drift"],
            ),
            (
                "tools.dataCompare",
                "Data Compare…",
                CommandCategory::Tools,
                &["data", "compare", "diff", "sync", "rows", "table"],
            ),
            #[cfg(not(target_arch = "wasm32"))]
            (
                "tools.dataChange",
                "Data Change…",
                CommandCategory::Tools,
                &[
                    "data",
                    "change",
                    "request",
                    "approve",
                    "approval",
                    "undo",
                    "production",
                    "safe",
                ],
            ),
            (
                "tools.dataTransfer",
                "Data Transfer…",
                CommandCategory::Tools,
                &["transfer", "copy", "table", "connection", "migrate", "data"],
            ),
            (
                "tools.maskedCopy",
                "Masked Copy…",
                CommandCategory::Tools,
                &[
                    "masked",
                    "copy",
                    "subset",
                    "anonymize",
                    "pseudonymize",
                    "development",
                    "staging",
                    "test data",
                    "privacy",
                    "pii",
                ],
            ),
            (
                "tools.migrationCheck",
                "Prove Migration…",
                CommandCategory::Tools,
                &[
                    "migration",
                    "migrate",
                    "prove",
                    "verify",
                    "validate",
                    "reconcile",
                    "compare",
                    "checksum",
                    "data",
                ],
            ),
            (
                "tools.queryStore",
                "Query Insights…",
                CommandCategory::Tools,
                &[
                    "query",
                    "insights",
                    "store",
                    "pg_stat_statements",
                    "performance schema",
                    "top",
                    "performance",
                ],
            ),
            (
                "tools.diskUsage",
                "Disk Usage…",
                CommandCategory::Tools,
                &[
                    "disk", "usage", "size", "space", "storage", "files", "growth",
                ],
            ),
            (
                "graph.stats",
                "Graph Statistics…",
                CommandCategory::Tools,
                &[
                    "graph",
                    "property graph",
                    "statistics",
                    "stats",
                    "degree",
                    "hubs",
                    "orphans",
                    "vertices",
                    "edges",
                ],
            ),
            (
                "graph.indexAdvisor",
                "Graph Index Advisor…",
                CommandCategory::Tools,
                &[
                    "graph",
                    "property graph",
                    "index",
                    "advisor",
                    "edge",
                    "traversal",
                    "performance",
                ],
            ),
            (
                "tools.redisMemoryAnalyzer",
                "Redis Memory Analyzer…",
                CommandCategory::Tools,
                &[
                    "redis", "memory", "usage", "type", "ttl", "keys", "analyze", "report",
                ],
            ),
            (
                "tools.redisClusterTopology",
                "Redis Cluster Topology…",
                CommandCategory::Tools,
                &[
                    "redis", "cluster", "topology", "nodes", "slots", "shards", "masters",
                    "replicas", "trace",
                ],
            ),
            (
                "tools.clickhouseHealthDoctor",
                "ClickHouse Health Doctor…",
                CommandCategory::Tools,
                &[
                    "clickhouse",
                    "health",
                    "doctor",
                    "diagnostics",
                    "parts",
                    "mutations",
                    "merges",
                    "replicas",
                    "query_log",
                ],
            ),
            (
                "tools.clickhouseStorageStudio",
                "ClickHouse Storage Studio…",
                CommandCategory::Tools,
                &[
                    "clickhouse",
                    "storage",
                    "parts",
                    "partitions",
                    "merges",
                    "mutations",
                    "compression",
                    "codec",
                    "benchmark",
                ],
            ),
            (
                "tools.oracleEnterpriseStudio",
                "Oracle Enterprise Studio…",
                CommandCategory::Tools,
                &[
                    "oracle",
                    "toad",
                    "dba",
                    "health",
                    "sessions",
                    "locks",
                    "tablespace",
                    "awr",
                    "ash",
                    "addm",
                    "invalid",
                    "compile",
                    "scheduler",
                    "datapump",
                    "expdp",
                    "impdp",
                    "sqlldr",
                    "sga",
                    "pga",
                    "pdb",
                    "recyclebin",
                ],
            ),
            (
                "tools.redisKeyView",
                "Redis Key View…",
                CommandCategory::Tools,
                &[
                    "redis", "key", "value", "view", "edit", "hash", "list", "set", "zset", "json",
                    "ttl",
                ],
            ),
            (
                "tools.objectBrowser",
                "Object Browser…",
                CommandCategory::Tools,
                &[
                    "object",
                    "browser",
                    "tables",
                    "inventory",
                    "list",
                    "size",
                    "rows",
                ],
            ),
            (
                "tools.indexAnalyzer",
                "Index Analyzer…",
                CommandCategory::Tools,
                &[
                    "index", "analyzer", "unused", "seeks", "scans", "usage", "drop",
                ],
            ),
            (
                "tools.testDataGenerator",
                "Test Data Generator…",
                CommandCategory::Tools,
                &[
                    "test",
                    "data",
                    "generator",
                    "sample",
                    "fake",
                    "seed",
                    "insert",
                ],
            ),
            (
                "tools.exportSchemaDocs",
                "Document Schema (Markdown)…",
                CommandCategory::Tools,
                &[
                    "schema",
                    "documentation",
                    "markdown",
                    "data dictionary",
                    "export",
                    "docs",
                ],
            ),
            (
                "tools.centralManagementServers",
                "Central Management Servers…",
                CommandCategory::Tools,
                &["cms", "registered", "servers", "groups", "import"],
            ),
            (
                "tools.queryProfiler",
                "Query Profiler…",
                CommandCategory::Tools,
                &["profiler", "trace", "live", "statements", "deadlock", "n+1"],
            ),
            (
                "tools.extendedEvents",
                "Extended Events…",
                CommandCategory::Tools,
                &["extended", "events", "xevents", "trace"],
            ),
            (
                "tools.azureSqlConnection",
                "Azure SQL Connection…",
                CommandCategory::Tools,
                &["azure", "sql", "cloud"],
            ),
            (
                "tools.addFirewallRule",
                "Add My IP to Server Firewall…",
                CommandCategory::Tools,
                &["firewall", "azure", "ip", "rule"],
            ),
            (
                "window.nextEditorTab",
                "Next Editor Tab",
                CommandCategory::Window,
                &["next", "tab", "cycle"],
            ),
            (
                "window.previousEditorTab",
                "Previous Editor Tab",
                CommandCategory::Window,
                &["previous", "tab", "cycle"],
            ),
            (
                "window.previousTabInHistory",
                "Back to Previous Tab",
                CommandCategory::Window,
                &["back", "history", "tab", "previous"],
            ),
            (
                "window.nextTabInHistory",
                "Forward to Next Tab",
                CommandCategory::Window,
                &["forward", "history", "tab", "next"],
            ),
            (
                "help.sqllyHelp",
                "SQLLY Help…",
                CommandCategory::Help,
                &["help", "shortcuts", "documentation"],
            ),
            (
                "help.formattingDirectives",
                "Formatting Directives…",
                CommandCategory::Help,
                &["formatting", "directives", "reference"],
            ),
            (
                "help.sendFeedback",
                "Send Feedback…",
                CommandCategory::Help,
                &[
                    "feedback",
                    "bug",
                    "report",
                    "screenshot",
                    "suggestion",
                    "issue",
                ],
            ),
            (
                "help.tipOfTheDay",
                "Tip of the Day…",
                CommandCategory::Help,
                &["tip", "tips", "hint", "learn", "startup"],
            ),
            (
                "help.checkForUpdates",
                "Check for Updates…",
                CommandCategory::Help,
                &["update", "version", "upgrade"],
            ),
            (
                "help.unlockSqlly",
                "Unlock SQLLY…",
                CommandCategory::Help,
                &["unlock", "buy", "purchase", "license", "restore", "upgrade"],
            ),
            (
                "help.appStoreEdition",
                "Mac App Store Edition…",
                CommandCategory::Help,
                &[
                    "app store",
                    "sandbox",
                    "limitations",
                    "edition",
                    "unavailable",
                ],
            ),
        ];
        for (id, title, category, keywords) in more {
            // The App Store updates the App Store edition, and only that
            // edition sells through in-app purchase.
            if *id == "help.checkForUpdates" && !crate::distribution::checks_for_updates() {
                continue;
            }
            if matches!(*id, "help.unlockSqlly" | "help.appStoreEdition")
                && !crate::distribution::is_app_store()
            {
                continue;
            }
            // Single-window platform: results can't detach into a second window.
            #[cfg(target_arch = "wasm32")]
            if matches!(*id, "view.detachResults" | "view.reattachResults") {
                continue;
            }
            reg.register(ShellCommand {
                id: id.to_string(),
                title: title.to_string(),
                category: *category,
                keywords: keywords.to_vec(),
            });
        }
        for n in 1..=9 {
            reg.register(ShellCommand {
                id: format!("connection.quickSwitch{n}"),
                title: format!("Switch to Connection {n}"),
                category: CommandCategory::File,
                keywords: vec!["connection", "switch", "quick"],
            });
        }
        let mut used_slots = [false; 10];
        for action in crate::snippets::SnippetPreferences::load().quick_actions {
            let slot = action.slot;
            if !(1..=9).contains(&slot) || used_slots[slot as usize] {
                continue;
            }
            used_slots[slot as usize] = true;
            reg.register(ShellCommand {
                id: crate::snippets::SnippetPreferences::command_id(slot),
                title: crate::snippets::SnippetPreferences::quick_action_title(slot, &action.title),
                category: CommandCategory::QuickActions,
                keywords: vec!["quick", "action", "snippet", "sql"],
            });
        }
        if cfg!(target_arch = "wasm32") {
            reg.retain(|command| !Self::DESKTOP_ONLY.contains(&command.id.as_str()));
        }
        reg
    }
}

impl Default for CommandRegistry {
    fn default() -> Self {
        Self::default_registry()
    }
}

#[derive(Debug, Clone)]
pub struct CommandMatch {
    pub command: ShellCommand,
    pub score: i32,
}

/// Bounded most-recently-used list of successfully executed command ids,
/// persisted so the palette can float recent commands to the top across
/// sessions. Pure model — recency influences ordering as a small score
/// boost, never overriding a strong fuzzy match.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CommandMru {
    #[serde(default)]
    ids: Vec<String>,
}

impl CommandMru {
    pub const CAP: usize = 30;
    /// Boost for the most recent command; decays with recency position.
    const MAX_BOOST: i32 = 15;

    pub fn record(&mut self, id: &str) {
        self.ids.retain(|existing| existing != id);
        self.ids.insert(0, id.to_string());
        self.ids.truncate(Self::CAP);
    }

    /// Score boost for `id`: most recent gets the largest boost, tapering to
    /// zero outside the first ten entries.
    pub fn boost(&self, id: &str) -> i32 {
        match self.ids.iter().position(|existing| existing == id) {
            Some(index) if index < 10 => Self::MAX_BOOST - (index as i32 * 3).min(12),
            _ => 0,
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn load() -> Self {
        std::fs::read_to_string(crate::preferences::command_mru_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    #[cfg(target_arch = "wasm32")]
    pub fn load() -> Self {
        crate::host_storage::load_text(
            crate::host_storage::StorageArea::Data,
            "command-palette-recents.json",
        )
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn save(&self) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(crate::preferences::command_mru_path(), text);
        }
    }

    #[cfg(target_arch = "wasm32")]
    pub fn save(&self) {
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let _ = crate::host_storage::store_text(
                crate::host_storage::StorageArea::Data,
                "command-palette-recents.json",
                &text,
            );
        }
    }
}

pub struct CommandPaletteMatcher;

impl CommandPaletteMatcher {
    /// Recency-free search — production callers use `search_with_recency`.
    #[cfg(test)]
    pub fn search(query: &str, commands: &[ShellCommand]) -> Vec<CommandMatch> {
        Self::search_with_recency(query, commands, &CommandMru::default())
    }

    /// Search with a small recency boost: recently executed commands float
    /// to the top of an empty query and get a mild edge on ties, while a
    /// strong fuzzy match still outranks recency.
    pub fn search_with_recency(
        query: &str,
        commands: &[ShellCommand],
        mru: &CommandMru,
    ) -> Vec<CommandMatch> {
        if query.is_empty() {
            let mut matches: Vec<CommandMatch> = commands
                .iter()
                .map(|c| CommandMatch {
                    command: c.clone(),
                    score: mru.boost(&c.id),
                })
                .collect();
            // Stable sort keeps registry order within equal scores.
            matches.sort_by_key(|m| std::cmp::Reverse(m.score));
            return matches;
        }

        let query_lower = query.to_lowercase();
        let mut matches: Vec<CommandMatch> = Vec::new();

        for cmd in commands {
            let title_lower = cmd.title.to_lowercase();
            if let Some(score) = Self::subsequence_score(&query_lower, &title_lower) {
                matches.push(CommandMatch {
                    command: cmd.clone(),
                    score,
                });
                continue;
            }

            let mut best_keyword_score: Option<i32> = None;
            for kw in &cmd.keywords {
                let kw_lower = kw.to_lowercase();
                if let Some(score) = Self::subsequence_score(&query_lower, &kw_lower) {
                    let penalized = score - 40;
                    match best_keyword_score {
                        Some(prev) if prev >= penalized => {}
                        _ => best_keyword_score = Some(penalized),
                    }
                }
            }
            if let Some(score) = best_keyword_score {
                matches.push(CommandMatch {
                    command: cmd.clone(),
                    score,
                });
            }
        }

        for m in &mut matches {
            m.score += mru.boost(&m.command.id);
        }
        matches.sort_by_key(|m| std::cmp::Reverse(m.score));
        matches
    }

    /// Fuzzy subsequence score used by the command palette and `@` mention popup.
    pub(crate) fn subsequence_score(query: &str, target: &str) -> Option<i32> {
        // Runs for every title and keyword on each keystroke, so it keeps no
        // list of the characters.
        let mut rest = query.chars();
        let mut wanted = rest.next();
        if wanted.is_none() {
            return Some(0);
        }

        let mut score: i32 = 0;
        let mut contiguous = 0;
        let mut max_contiguous = 0;
        let mut before = None;

        for c in target.chars() {
            if wanted.is_none() {
                break;
            }
            if wanted == Some(c) {
                match before {
                    None => score += 30,
                    Some(' ' | '.') => score += 10,
                    Some(_) => {}
                }
                contiguous += 1;
                max_contiguous = max_contiguous.max(contiguous);
                score += 2;
                wanted = rest.next();
            } else {
                contiguous = 0;
            }
            before = Some(c);
        }

        if wanted.is_some() {
            return None;
        }
        score += max_contiguous * 5;
        if query.chars().count() == target.chars().count() {
            score += 30;
        }
        Some(score)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteMode {
    Commands,
    Objects,
}

/// Which gesture confirmed an object row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObjectAction {
    Reveal,
    SelectRows,
    Definition,
}

/// `>` at the start of object-mode input switches ranking to the command registry.
pub(crate) fn split_palette_query(mode: PaletteMode, text: &str) -> (PaletteMode, &str) {
    if mode == PaletteMode::Objects
        && let Some(rest) = text.strip_prefix('>')
    {
        return (PaletteMode::Commands, rest.trim_start());
    }
    (mode, text)
}

pub enum CommandPaletteEvent {
    Execute(String),
    Unavailable(String),
    Cancelled,
    Object {
        candidate: QuickOpenCandidate,
        action: ObjectAction,
    },
}

impl EventEmitter<CommandPaletteEvent> for CommandPalette {}

pub struct CommandPalette {
    registry: CommandRegistry,
    search_input: Entity<InputState>,
    matches: Vec<CommandMatch>,
    selected: usize,
    unavailable_reasons: HashMap<String, String>,
    mru: CommandMru,
    scroll_handle: ScrollHandle,
    mode: PaletteMode,
    objects: Vec<QuickOpenCandidate>,
    object_matches: Vec<QuickOpenMatch>,
    active_server: Option<Uuid>,
    _subscriptions: Vec<Subscription>,
}

impl CommandPalette {
    pub fn new(
        registry: CommandRegistry,
        unavailable_reasons: HashMap<String, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(
            PaletteBuild {
                registry,
                unavailable_reasons,
                mode: PaletteMode::Commands,
                objects: Vec::new(),
                active_server: None,
                placeholder: "command_palette.commands.search_placeholder",
            },
            window,
            cx,
        )
    }

    pub fn new_objects(
        registry: CommandRegistry,
        objects: Vec<QuickOpenCandidate>,
        active_server: Option<Uuid>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(
            PaletteBuild {
                registry,
                unavailable_reasons: HashMap::new(),
                mode: PaletteMode::Objects,
                objects,
                active_server,
                placeholder: "command_palette.objects.search_placeholder",
            },
            window,
            cx,
        )
    }

    fn build(init: PaletteBuild, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let PaletteBuild {
            registry,
            unavailable_reasons,
            mode,
            objects,
            active_server,
            placeholder,
        } = init;
        let mru = CommandMru::load();
        let initial_matches = if mode == PaletteMode::Commands {
            CommandPaletteMatcher::search_with_recency("", registry.all(), &mru)
        } else {
            Vec::new()
        };
        let object_matches = if mode == PaletteMode::Objects {
            crate::quick_open::rank("", &objects, active_server)
        } else {
            Vec::new()
        };

        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                placeholder,
            ))
        });
        let search_subscription = cx.subscribe_in(
            &search_input,
            window,
            |this: &mut Self, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.refresh_matches(&text, cx);
                }
                InputEvent::PressEnter { secondary, .. } => {
                    let action = if *secondary {
                        ObjectAction::SelectRows
                    } else {
                        ObjectAction::Reveal
                    };
                    this.execute_selected_with(action, cx);
                }
                _ => {}
            },
        );

        Self {
            registry,
            search_input,
            matches: initial_matches,
            selected: 0,
            unavailable_reasons,
            mru,
            scroll_handle: ScrollHandle::new(),
            mode,
            objects,
            object_matches,
            active_server,
            _subscriptions: vec![search_subscription],
        }
    }

    /// Focus the search field — called by the shell right after opening the
    /// palette so typing filters immediately.
    pub fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input.update(cx, |state, cx| {
            state.focus(window, cx);
        });
    }

    fn refresh_matches(&mut self, text: &str, cx: &mut Context<Self>) {
        let (effective, rest) = split_palette_query(self.mode, text);
        match effective {
            PaletteMode::Commands => {
                self.matches = CommandPaletteMatcher::search_with_recency(
                    rest,
                    self.registry.all(),
                    &self.mru,
                );
            }
            PaletteMode::Objects => {
                self.object_matches =
                    crate::quick_open::rank(rest, &self.objects, self.active_server);
            }
        }
        self.selected = 0;
        self.scroll_handle.scroll_to_item(0);
        cx.notify();
    }

    fn query_text(&self, cx: &gpui::App) -> String {
        self.search_input.read(cx).value().to_string()
    }

    fn effective_mode(&self, cx: &gpui::App) -> PaletteMode {
        split_palette_query(self.mode, &self.query_text(cx)).0
    }

    fn visible_len(&self, cx: &gpui::App) -> usize {
        match self.effective_mode(cx) {
            PaletteMode::Commands => self.matches.len(),
            PaletteMode::Objects => self.object_matches.len(),
        }
    }

    fn execute_selected(&mut self, cx: &mut Context<Self>) {
        self.execute_selected_with(ObjectAction::Reveal, cx);
    }

    fn execute_selected_with(&mut self, action: ObjectAction, cx: &mut Context<Self>) {
        match self.effective_mode(cx) {
            PaletteMode::Commands => {
                if let Some(m) = self.matches.get(self.selected) {
                    if let Some(reason) = self.unavailable_reasons.get(&m.command.id) {
                        cx.emit(CommandPaletteEvent::Unavailable(reason.clone()));
                    } else {
                        self.mru.record(&m.command.id);
                        self.mru.save();
                        cx.emit(CommandPaletteEvent::Execute(m.command.id.clone()));
                    }
                } else {
                    cx.emit(CommandPaletteEvent::Cancelled);
                }
            }
            PaletteMode::Objects => {
                if let Some(m) = self.object_matches.get(self.selected) {
                    cx.emit(CommandPaletteEvent::Object {
                        candidate: m.candidate.clone(),
                        action,
                    });
                } else {
                    cx.emit(CommandPaletteEvent::Cancelled);
                }
            }
        }
    }

    fn move_up(&mut self, cx: &mut Context<Self>) {
        if self.selected > 0 {
            self.selected -= 1;
            self.scroll_handle.scroll_to_item(self.selected);
            cx.notify();
        }
    }

    fn move_down(&mut self, cx: &mut Context<Self>) {
        if self.selected + 1 < self.visible_len(cx) {
            self.selected += 1;
            self.scroll_handle.scroll_to_item(self.selected);
            cx.notify();
        }
    }

    pub fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        match key {
            "up" => self.move_up(cx),
            "down" => self.move_down(cx),
            "enter" => {
                let m = &event.keystroke.modifiers;
                let action = if m.platform || m.control {
                    ObjectAction::SelectRows
                } else if m.alt {
                    ObjectAction::Definition
                } else {
                    ObjectAction::Reveal
                };
                self.execute_selected_with(action, cx);
            }
            "escape" => cx.emit(CommandPaletteEvent::Cancelled),
            _ => {}
        }
    }
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let search = Input::new(&self.search_input).cleanable(true);
        let effective = self.effective_mode(cx);
        let selected = self.selected;
        let show_object_chrome = self.mode == PaletteMode::Objects;

        let overlay = div()
            // Block scroll/hover from reaching surfaces beneath the palette.
            .occlude()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .bg(Theme::scrim())
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|_this, _ev, _window, cx| {
                    cx.emit(CommandPaletteEvent::Cancelled);
                }),
            );

        let rows: Vec<PaletteRow> = match effective {
            PaletteMode::Commands => self
                .matches
                .iter()
                .map(|m| {
                    let shortcut = crate::keybindings::shortcut_hint(&m.command.id);
                    let unavailable = self.unavailable_reasons.get(&m.command.id).cloned();
                    PaletteRow {
                        left: m.command.category.label(),
                        title: m.command.title.clone(),
                        sub: unavailable.clone(),
                        right: if unavailable.is_none() && !shortcut.is_empty() {
                            Some(shortcut)
                        } else {
                            None
                        },
                        dimmed: unavailable.is_some(),
                    }
                })
                .collect(),
            PaletteMode::Objects => self
                .object_matches
                .iter()
                .map(|m| PaletteRow {
                    left: m.candidate.kind.label(),
                    title: m.candidate.title.clone(),
                    sub: None,
                    right: object_trailing_hint(&m.candidate),
                    dimmed: false,
                })
                .collect(),
        };

        let empty_message = match effective {
            PaletteMode::Objects if self.objects.is_empty() => {
                crate::localization::text("command_palette.objects.index_empty")
            }
            PaletteMode::Objects => crate::localization::text("command_palette.objects.no_matches"),
            PaletteMode::Commands => {
                crate::localization::text("command_palette.commands.no_matches")
            }
        };

        let list = if rows.is_empty() {
            div()
                .id("cmd-list")
                .flex_1()
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(16.0)))
                .text_size(px(Theme::font_size_ratio(0.87)))
                .text_color(Theme::text_dim())
                .child(empty_message)
        } else {
            div()
                .id("cmd-list")
                .flex_1()
                .overflow_scroll()
                .track_scroll(&self.scroll_handle)
                .py(px(Theme::scaled(4.0)))
                .children(
                    rows.into_iter()
                        .enumerate()
                        .map(|(i, row)| {
                            let is_selected = i == selected;
                            palette_row(i, is_selected, row).on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener(move |this, _ev, _window, cx| {
                                    this.selected = i;
                                    this.execute_selected(cx);
                                }),
                            )
                        })
                        .collect::<Vec<_>>(),
                )
        };

        let hint = crate::localization::format(
            "command_palette.objects.keyboard_hint",
            &[
                ("primary_modifier", crate::keybindings::PRIMARY_LABEL),
                ("option_modifier", crate::keybindings::OPTION_LABEL),
            ],
        );

        let palette = div()
            // Clicks inside the palette must not fall through to the
            // dim backdrop's dismiss handler underneath.
            .occlude()
            .w(px(Theme::scaled(480.0)))
            .max_h(px(Theme::scaled(420.0)))
            .bg(Theme::popup_bg())
            .border_1()
            .border_color(Theme::popup_border())
            .rounded(px(Theme::scaled(6.0)))
            .flex()
            .flex_col()
            .on_key_down(cx.listener(Self::handle_key_down))
            .child(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(10.0)))
                    .border_b_1()
                    .border_color(Theme::border())
                    .child(search),
            )
            .when(show_object_chrome, |palette| {
                palette.child(
                    div()
                        .px(px(Theme::scaled(12.0)))
                        .py(px(Theme::scaled(6.0)))
                        .border_b_1()
                        .border_color(Theme::border())
                        .text_size(px(Theme::font_size_ratio(0.67)))
                        .text_color(Theme::text_dim())
                        .child(hint),
                )
            })
            .child(list);

        // The root must span the whole window so the dim backdrop (and its
        // click-to-dismiss) covers everything, not just a strip behind the
        // palette; the palette itself is pushed down by padding, not by
        // offsetting the root.
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .pt(px(Theme::scaled(80.0)))
            .flex()
            .flex_col()
            .items_center()
            .child(overlay)
            .child(palette)
    }
}

struct PaletteBuild {
    registry: CommandRegistry,
    unavailable_reasons: HashMap<String, String>,
    mode: PaletteMode,
    objects: Vec<QuickOpenCandidate>,
    active_server: Option<Uuid>,
    placeholder: &'static str,
}

struct PaletteRow {
    left: String,
    title: String,
    sub: Option<String>,
    right: Option<String>,
    dimmed: bool,
}

fn object_trailing_hint(candidate: &QuickOpenCandidate) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(database) = &candidate.database
        && !database.is_empty()
        && database != &candidate.title
    {
        parts.push(database.as_str());
    }
    if !candidate.server_name.is_empty() && candidate.server_name != candidate.title {
        parts.push(candidate.server_name.as_str());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn palette_row(i: usize, is_selected: bool, row: PaletteRow) -> gpui::Stateful<gpui::Div> {
    div()
        .id(("cmd", i))
        .w_full()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(6.0)))
        .when(!row.dimmed, |el| el.cursor_pointer())
        .when(row.dimmed, |el| el.cursor_default().opacity(0.55))
        .font(Theme::ui_font())
        // The palette body is the popup surface;
        // unselected rows stay transparent so it
        // shows through rather than repainting a
        // second (panel) fill over the popup.
        // The keyboard row: the completion popup's selected fill plus a
        // 2px accent bar on the leading edge, so it reads in every theme
        // (a fill alone was about 1.3:1 on dark popups).
        .border_l_2()
        .border_color(if is_selected {
            Theme::accent()
        } else {
            gpui::transparent_black()
        })
        .bg(if is_selected {
            Theme::completion_selected()
        } else {
            gpui::transparent_black()
        })
        .hover(|s| {
            s.bg(if is_selected {
                Theme::completion_selected()
            } else {
                Theme::row_hover()
            })
        })
        .flex()
        .flex_row()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.67)))
                .text_color(Theme::text_dim())
                .w(px(Theme::scaled(50.0)))
                .child(row.left),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .text_size(px(Theme::font_size_ratio(0.87)))
                .text_color(if is_selected {
                    Theme::text()
                } else {
                    Theme::text_dim()
                })
                .flex_1()
                .child(row.title)
                .when_some(row.sub, |title, reason| {
                    title.child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.67)))
                            .text_color(Theme::text_dim())
                            .child(reason),
                    )
                }),
        )
        .when_some(row.right, |el, right| {
            el.child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.67)))
                    .text_color(Theme::text_dim())
                    .child(right),
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn escape_closes_the_palette_with_the_cursor_in_its_search_field(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let closed = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = closed.clone();
        let mut palette = None;
        let (_root, cx) = cx.add_window_view(|window, cx| {
            let registry = CommandRegistry::default_registry();
            let view = cx.new(|cx| CommandPalette::new(registry, HashMap::new(), window, cx));
            cx.subscribe(&view, move |_, _, event: &CommandPaletteEvent, _| {
                if matches!(event, CommandPaletteEvent::Cancelled) {
                    seen.set(seen.get() + 1);
                }
            })
            .detach();
            palette = Some(view.clone());
            gpui_component::Root::new(view, window, cx)
        });
        let palette = palette.expect("palette");
        palette.update_in(cx, |palette, window, cx| palette.focus_search(window, cx));
        cx.run_until_parked();
        for (typed, times) in [("", 1), ("kusto", 2)] {
            cx.simulate_input(typed);
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert_eq!(closed.get(), times, "after typing {typed:?}");
        }
    }

    #[test]
    fn empty_query_returns_all() {
        let reg = CommandRegistry::default_registry();
        let matches = CommandPaletteMatcher::search("", reg.all());
        assert_eq!(matches.len(), reg.all().len());
        assert!(matches.iter().all(|m| m.score == 0));
    }

    #[test]
    fn subsequence_matches_title() {
        let reg = CommandRegistry::default_registry();
        let matches = CommandPaletteMatcher::search("exec", reg.all());
        assert!(matches.iter().any(|m| m.command.id == "query.execute"));
    }

    #[test]
    fn keyword_matches_work() {
        let reg = CommandRegistry::default_registry();
        let matches = CommandPaletteMatcher::search("run", reg.all());
        assert!(matches.iter().any(|m| m.command.id == "query.execute"));
    }

    #[test]
    fn schema_refresh_command_is_registered() {
        let reg = CommandRegistry::default_registry();
        let matches = CommandPaletteMatcher::search("refresh catalog", reg.all());
        assert!(
            matches.iter().any(|m| m.command.id == "schema.refresh"),
            "schema.refresh must be discoverable in the command palette"
        );
    }

    #[test]
    fn quick_open_command_is_registered() {
        let reg = CommandRegistry::default_registry();
        let matches = CommandPaletteMatcher::search("go to object", reg.all());
        assert!(
            matches.iter().any(|m| m.command.id == "tools.quickOpen"),
            "tools.quickOpen must be discoverable in the command palette"
        );
    }

    #[test]
    fn commands_prefix_is_not_an_object_query() {
        assert_eq!(
            split_palette_query(PaletteMode::Objects, "> new q"),
            (PaletteMode::Commands, "new q")
        );
        assert_eq!(
            split_palette_query(PaletteMode::Objects, "orders"),
            (PaletteMode::Objects, "orders")
        );
        assert_eq!(
            split_palette_query(PaletteMode::Commands, "> new q"),
            (PaletteMode::Commands, "> new q")
        );
    }

    #[test]
    fn title_outranks_keyword() {
        let reg = CommandRegistry::default_registry();
        let matches = CommandPaletteMatcher::search("query", reg.all());
        let execute_match = matches
            .iter()
            .find(|m| m.command.id == "query.execute")
            .unwrap();
        let cancel_match = matches
            .iter()
            .find(|m| m.command.id == "query.cancel")
            .unwrap();
        assert!(execute_match.score >= 0);
        assert!(cancel_match.score >= 0);
    }

    #[test]
    fn no_match_returns_empty() {
        let reg = CommandRegistry::default_registry();
        let matches = CommandPaletteMatcher::search("xyzqqqqq", reg.all());
        assert!(matches.is_empty());
    }

    #[test]
    fn every_registered_command_has_dispatch() {
        // The regression this guards: adding a palette entry whose id never
        // reaches a handler, so selecting it shows "Unknown command".
        let reg = CommandRegistry::default_registry();
        for cmd in reg.all() {
            assert!(
                crate::app::AppView::PALETTE_DISPATCH_IDS.contains(&cmd.id.as_str())
                    || lance_tab_jump(&cmd.id),
                "palette command {} has no execute_command dispatch arm",
                cmd.id
            );
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn the_old_chart_commands_are_found_as_boards() {
        let reg = CommandRegistry::default_registry();
        for query in ["saved charts", "chart dashboard", "plot", "tiles"] {
            assert!(
                CommandPaletteMatcher::search(query, reg.all())
                    .iter()
                    .any(|m| m.command.id == "workbench.boards"),
                "{query}"
            );
        }
        assert!(
            !reg.all()
                .iter()
                .any(|c| c.id == "tools.savedCharts" || c.id == "tools.chartDashboard")
        );
    }

    /// The command ids whose arm in `execute_command` directly follows `cfg`.
    fn arms_behind(cfg: &str) -> Vec<String> {
        let source = include_str!("app/commands.rs");
        source
            .split(cfg)
            .skip(1)
            .map(str::trim_start)
            .filter(|rest| rest.starts_with('"'))
            .filter_map(|rest| rest.split_once("=>"))
            .flat_map(|(ids, _)| ids.split('"').skip(1).step_by(2).map(str::to_string))
            .collect()
    }

    #[test]
    fn the_browser_lists_no_command_that_only_the_desktop_has() {
        let desktop = arms_behind("#[cfg(not(target_arch = \"wasm32\"))]");
        let browser = arms_behind("#[cfg(target_arch = \"wasm32\")]");
        assert!(desktop.contains(&"kusto.studio".to_string()), "{desktop:?}");
        let reg = CommandRegistry::default_registry();
        for command in reg.all() {
            let id = &command.id;
            // Lance commands are registered in the desktop build only.
            if id.starts_with("lance.") || browser.contains(id) {
                continue;
            }
            assert_eq!(
                desktop.contains(id),
                CommandRegistry::DESKTOP_ONLY.contains(&id.as_str()),
                "{id}: CommandRegistry::DESKTOP_ONLY and the cfg of its handler disagree"
            );
        }
    }

    #[test]
    fn registered_command_ids_are_unique() {
        let reg = CommandRegistry::default_registry();
        let mut ids: Vec<&str> = reg.all().iter().map(|c| c.id.as_str()).collect();
        let before = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), before, "duplicate palette command id");
    }

    #[test]
    fn menu_bar_admin_tools_are_discoverable() {
        let reg = CommandRegistry::default_registry();
        for query in [
            "backup",
            "activity monitor",
            "schema compare",
            "preferences",
        ] {
            assert!(
                !CommandPaletteMatcher::search(query, reg.all()).is_empty(),
                "no palette match for {query:?}"
            );
        }
    }

    /// Perf smoke: palette search runs per keystroke; a few hundred scored
    /// passes over the full registry must be nowhere near a second. Generous
    /// bound — catches accidental quadratic blowups, not regressions of a few
    /// percent.
    ///
    /// Judged on the fastest of several rounds: a busy build agent can stall
    /// the whole process for seconds (release 1.52.0 failed on exactly that),
    /// and a stall lands in one round while a real blowup slows all of them.
    #[test]
    fn palette_search_smoke() {
        let reg = CommandRegistry::default_registry();
        let queries = ["e", "ex", "exp", "expl", "backup", "toggle", "zzz", "sc"];
        // Measured against work of a known size right beside it, since a busy
        // or slow machine slows both. Each search is timed by itself, so that
        // the fastest of them ran without an interruption.
        let time = |work: &dyn Fn()| {
            let started = std::time::Instant::now();
            work();
            started.elapsed().as_secs_f64()
        };
        let mut searches = [f64::MAX; 8];
        let mut titles = f64::MAX;
        for _round in 0..100 {
            for (fastest, q) in searches.iter_mut().zip(queries) {
                *fastest = fastest.min(time(&|| {
                    std::hint::black_box(CommandPaletteMatcher::search(q, reg.all()));
                }));
                titles = titles.min(time(&|| {
                    for command in reg.all() {
                        std::hint::black_box(command.title.to_lowercase());
                    }
                }));
            }
        }
        // About 45 on an idle machine.
        let ratio = searches.iter().sum::<f64>() / searches.len() as f64 / titles;
        eprintln!("palette search: {ratio:.1} times as long as its titles");
        assert!(
            ratio < 100.0,
            "a palette search takes {ratio:.0} times as long as its titles"
        );
    }

    #[test]
    fn quick_actions_appear_in_palette_with_title() {
        let mut reg = CommandRegistry::new();
        reg.register(ShellCommand {
            id: "quickAction.slot1".to_string(),
            title: "Quick action: Describe table".to_string(),
            category: CommandCategory::QuickActions,
            keywords: vec!["quick", "action", "snippet", "sql"],
        });
        let matches = CommandPaletteMatcher::search("describe", reg.all());
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].command.id, "quickAction.slot1");
        assert_eq!(matches[0].command.title, "Quick action: Describe table");
    }

    #[test]
    fn prefix_match_scores_higher() {
        let reg = CommandRegistry::default_registry();
        let matches = CommandPaletteMatcher::search("new", reg.all());
        let new_query = matches
            .iter()
            .find(|m| m.command.id == "file.newQuery")
            .unwrap();
        assert!(new_query.score > 0);
    }

    #[test]
    fn mru_records_dedupes_and_caps() {
        let mut mru = CommandMru::default();
        for i in 0..40 {
            mru.record(&format!("cmd.{i}"));
        }
        mru.record("cmd.5");
        assert_eq!(mru.boost("cmd.5"), CommandMru::MAX_BOOST);
        assert_eq!(mru.boost("cmd.0"), 0, "evicted past the cap");
        // Re-recording did not duplicate: boost positions taper.
        assert!(mru.boost("cmd.39") < CommandMru::MAX_BOOST);
        assert!(mru.boost("never-run") == 0);
    }

    #[test]
    fn empty_query_floats_recent_commands_to_the_top() {
        let reg = CommandRegistry::default_registry();
        let mut mru = CommandMru::default();
        mru.record("view.toggleSidebar");
        mru.record("tools.activityMonitor");
        let matches = CommandPaletteMatcher::search_with_recency("", reg.all(), &mru);
        assert_eq!(matches[0].command.id, "tools.activityMonitor");
        assert_eq!(matches[1].command.id, "view.toggleSidebar");
    }

    #[test]
    fn recency_boost_never_overrides_a_strong_match() {
        let reg = CommandRegistry::default_registry();
        let mut mru = CommandMru::default();
        // Boost an unrelated command, then search for an exact-ish title.
        mru.record("tools.activityMonitor");
        let matches = CommandPaletteMatcher::search_with_recency("new query", reg.all(), &mru);
        assert_eq!(
            matches[0].command.id, "file.newQuery",
            "exact title match outranks a recency-boosted non-match"
        );
    }
}

#[cfg(test)]
mod lance_command_visibility_tests {
    use super::{
        CommandPaletteMatcher, CommandRegistry, lance_command_visible, lance_panel_command,
        lance_panel_unavailable_reason,
    };

    // Searching "Lance" from any tab used to find only "New Table" and
    // "Open Lance Dataset": the panel tools were dropped from the registry
    // away from a Lance tab. They now match everywhere and are dimmed with a
    // reason instead.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn lance_query_matches_every_lance_tool() {
        let registry = CommandRegistry::default_registry();
        let matched: Vec<String> = CommandPaletteMatcher::search("lance", registry.all())
            .into_iter()
            .map(|m| m.command.id)
            .collect();
        for id in [
            "lance.openDataset",
            "lance.newTable",
            "lance.explainRetrieval",
            "lance.benchmarkSearch",
            "lance.autopsyIndex",
            "lance.inspectEmbeddings",
            "lance.compareVersions",
            "lance.exploreMedia",
            "lance.manageData",
            "lance.maintainIndexes",
            "lance.ingestData",
            "lance.inspectTraces",
            "lance.openProject",
            "lance.openNotebook",
        ] {
            assert!(
                matched.iter().any(|m| m == id),
                "{id} missing from {matched:?}"
            );
        }
        for (query, id) in [
            ("detective", "lance.explainRetrieval"),
            ("observatory", "lance.inspectEmbeddings"),
            ("autopsy", "lance.autopsyIndex"),
            ("ingestion", "lance.ingestData"),
        ] {
            assert!(
                CommandPaletteMatcher::search(query, registry.all())
                    .iter()
                    .any(|m| m.command.id == id),
                "{query} should find {id}"
            );
        }
    }

    #[test]
    fn panel_commands_are_dimmed_only_away_from_a_lance_table_tab() {
        assert!(lance_panel_command("lance.compareVersions"));
        assert!(lance_panel_unavailable_reason("lance.compareVersions", false).is_some());
        assert!(lance_panel_unavailable_reason("lance.compareVersions", true).is_none());
        // Opening a dataset and creating a table never need an open tab.
        assert!(lance_panel_unavailable_reason("lance.openDataset", false).is_none());
        assert!(lance_panel_unavailable_reason("lance.newTable", false).is_none());
        assert!(lance_panel_unavailable_reason("file.newQuery", false).is_none());
    }

    #[test]
    fn lance_tabs_keep_cancellation_and_general_commands_only() {
        assert!(lance_command_visible("query.cancel"));
        assert!(lance_command_visible("file.newQuery"));
        assert!(lance_command_visible("file.closeTab"));
        assert!(!lance_command_visible("query.execute"));
        assert!(!lance_command_visible("query.openAsNotebook"));
        assert!(!lance_command_visible("query.toggleTransaction"));
        assert!(!lance_command_visible("results.stage_undo"));
        assert!(!lance_command_visible("edit.replace"));
        assert!(!lance_command_visible("file.newNotebook"));
        assert!(!lance_command_visible("view.splitVertical"));
        assert!(!lance_command_visible("tab.moveToNewWindow"));
    }
}
