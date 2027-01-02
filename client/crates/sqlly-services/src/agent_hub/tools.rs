//! Which tools a key offers.

use super::key::AgentScope;

/// Whether a key has the tool only when its list names it. `fabric_*` signs in
/// with a token of the computer and not through a connection, and an app
/// command acts with the rights of the person at the screen.
pub fn named_only(tool: &str) -> bool {
    tool.starts_with("fabric_") || tool == "run_app_command"
}

/// The tool behind the name a call is logged under.
fn tool_of(name: &str) -> &str {
    match name {
        "resource:schema" => "get_schema_context",
        "resource:table" => "describe_table",
        "resource:profile" => "profile_table",
        "resource:ddl" => "get_object_ddl",
        other => other,
    }
}

pub fn allowed(scope: &AgentScope, name: &str) -> bool {
    let tool = tool_of(name);
    // Saved queries and history have a switch of their own, checked by the
    // policy. A probe belongs to the tool that was let in before it.
    if name.starts_with("resource:") && tool == name || name == "generated_query" {
        return true;
    }
    if scope.tools.is_empty() {
        !named_only(tool)
    } else {
        scope.tools.iter().any(|named| named == tool)
    }
}

/// Tools that belong together, for choosing them. Every tool is in one group.
pub struct Group {
    pub id: &'static str,
    pub tools: &'static [&'static str],
}

pub const GROUPS: &[Group] = &[
    Group {
        id: "explore",
        tools: &[
            "list_connections",
            "list_connection_groups",
            "get_connection_rules",
            "list_databases",
            "list_schemas",
            "list_tables",
            "describe_table",
            "list_relationships",
            "find_relationships",
            "find_join_path",
            "plan_joins",
            "get_schema_context",
            "get_task_context",
            "search_schema",
            "tour_database",
            "get_er_diagram",
            "list_code_objects",
            "get_object_ddl",
            "trace_object",
            "session_receipt",
        ],
    },
    Group {
        id: "data",
        tools: &[
            "run_readonly_query",
            "get_sample_rows",
            "search_across_tables",
            "profile_table",
            "compare_table_data",
            "compare_queries",
            "trace_rows",
            "row_story",
            "explain_change",
            "check_referential_integrity",
        ],
    },
    Group {
        id: "analyze",
        tools: &[
            "explain_query",
            "estimate_query",
            "preflight_query",
            "compare_query_plans",
            "inspect_indexes",
            "inspect_server_activity",
            "schema_checkup",
            "map_sensitive_data",
            "diff_schemas",
            "impact_analysis",
            "blast_radius",
            "lint_sql",
            "translate_sql",
            "generate_migration_sql",
        ],
    },
    Group {
        id: "change",
        tools: &["propose_write", "get_proposal_status", "simulate_write"],
    },
    Group {
        id: "app",
        tools: &[
            "open_in_app",
            "open_diagram",
            "open_result_window",
            "list_app_commands",
        ],
    },
    Group {
        id: "memory",
        tools: &["remember", "recall", "forget"],
    },
    Group {
        id: "lance",
        tools: &[
            "lance_table_overview",
            "lance_list_indexes",
            "lance_list_versions",
            "lance_vector_search",
            "lance_fts_search",
            "lance_explain_search",
            "lance_hybrid_search",
            "lance_diagnose_miss",
            "lance_sql",
        ],
    },
    Group {
        id: "kusto",
        tools: &[
            "kusto_list_tables",
            "kusto_list_functions",
            "kusto_table_schema",
            "kusto_sample",
            "kusto_query",
            "kusto_explain",
            "kusto_lint",
            "kusto_format",
        ],
    },
    Group {
        id: "commands",
        tools: &["run_app_command"],
    },
    Group {
        id: "fabric",
        tools: &[
            "fabric_inventory",
            "fabric_search",
            "fabric_lineage",
            "fabric_hotspots",
            "fabric_preflight",
            "fabric_table_health",
            "fabric_direct_lake",
            "fabric_delta_history",
            "fabric_tsql_lint",
            "fabric_bpa",
            "fabric_column_impact",
            "fabric_effective_access",
            "fabric_maintenance_plan",
            "fabric_schedule_optimize",
            "fabric_capacity_metrics",
            "fabric_freshness_sla",
            "fabric_tenant_audit",
            "fabric_onelake_files",
            "fabric_ai_cost",
            "fabric_capacities",
            "fabric_capacity_health",
            "fabric_capacity_refreshes",
            "fabric_catalog_search",
            "fabric_chargeback",
            "fabric_connection_check",
            "fabric_cost_estimate",
            "fabric_data_agents",
            "fabric_deploy_check",
            "fabric_domains",
            "fabric_explain_error",
            "fabric_git_status",
            "fabric_item_access",
            "fabric_item_endpoints",
            "fabric_item_schedules",
            "fabric_labels",
            "fabric_library_variables",
            "fabric_mcp_servers",
            "fabric_mirroring",
            "fabric_mirroring_limits",
            "fabric_model_direct_lake_status",
            "fabric_model_refreshes",
            "fabric_model_sources",
            "fabric_monitoring_kql",
            "fabric_onelake",
            "fabric_query_insights",
            "fabric_schema_compare",
            "fabric_schema_dependencies",
            "fabric_schema_migration_check",
            "fabric_spark_sessions",
            "fabric_sql_audit",
            "fabric_tsql_fix_brief",
            "fabric_warehouse_snapshots",
        ],
    },
];

/// What a key without a list of its own offers.
pub fn standard() -> Vec<String> {
    GROUPS
        .iter()
        .flat_map(|group| group.tools)
        .filter(|tool| !named_only(tool))
        .map(|tool| (*tool).to_string())
        .collect()
}
