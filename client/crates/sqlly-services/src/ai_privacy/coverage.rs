//! Fails when code that can contact a host appears without an entry in the
//! list the Privacy page shows.
//!
//! A new HTTP client: build it with `sqlly_ai::outbound::Client::new(Feature::…)`
//! and it needs no entry here. Anything else that opens a connection or starts
//! a program is listed below with the feature it belongs to, after checking
//! that offline mode treats it as that feature's rule says.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use sqlly_ai::outbound::Feature;

/// Ways to open a connection without going through the guarded client.
const NETWORK: &[&str] = &[
    "reqwest::Client::new",
    "reqwest::ClientBuilder",
    "reqwest::blocking",
    "reqwest::get(",
    "Client::builder()",
    "Client::new()",
    "ClientBuilder::new()",
    "TcpStream::connect",
    "TcpSocket::new",
    "to_socket_addrs()",
    "lookup_host(",
    "UdpSocket::bind",
    "UnixStream::connect",
    "connect_async",
    "connect_tls(",
    "connect_tls_with(",
    "ureq::",
    "hyper::client",
    "hyper_util::client",
    "aws_config::",
    "lettre::",
];

const PROGRAMS: &[&str] = &["Command::new("];

/// Files that open connections themselves, and what for.
const NETWORK_FILES: &[(&str, Feature)] = &[
    ("apps/cli/src/fabric_cmd.rs", Feature::Fabric),
    ("apps/cli/src/fabric_cmd/agents.rs", Feature::Fabric),
    ("apps/cli/src/mcp/fabric.rs", Feature::Fabric),
    ("apps/cli/src/mcp/fabric/onelake_ops.rs", Feature::Fabric),
    // Asks this machine's own metadata address for a managed identity.
    (
        "apps/gpui/src/entra_credential_flow.rs",
        Feature::CloudSignIn,
    ),
    ("apps/gpui/src/fabric_studio/transport.rs", Feature::Fabric),
    (
        "apps/gpui/src/fabric_studio/transport/mcp.rs",
        Feature::Fabric,
    ),
    ("apps/gpui/src/remote_session.rs", Feature::RelayConnection),
    // The guarded client itself.
    ("crates/sqlly-ai/src/outbound.rs", Feature::AiChat),
    // No app depends on this crate.
    (
        "crates/sqlly-diagram-transport-remote/src/native.rs",
        Feature::RelayConnection,
    ),
    // DynamoDB, Firestore, Cosmos DB, Qdrant and Pinecone, through the
    // connection's own TLS settings and tunnel.
    (
        "crates/sqlly-docstore/src/shared.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/bigquery/client.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/clickhouse/mod.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/databricks/http.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/kusto/mod.rs",
        Feature::DatabaseConnection,
    ),
    // The proxy of that client.
    (
        "crates/sqlly-engines/src/kusto/proxy.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/libsql/mod.rs",
        Feature::DatabaseConnection,
    ),
    ("crates/sqlly-engines/src/pg/oauth.rs", Feature::CloudSignIn),
    (
        "crates/sqlly-engines/src/redis/cluster.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/redis/diagnose.rs",
        Feature::DatabaseConnection,
    ),
    // Looks up the near end of a connection's own tunnel.
    (
        "crates/sqlly-engines/src/redis/mod.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/snowflake/wire.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/ssh/proxy.rs",
        Feature::DatabaseConnection,
    ),
    // Opens the socket for `tds/client.rs`.
    (
        "crates/sqlly-engines/src/tcp_dial.rs",
        Feature::DatabaseConnection,
    ),
    (
        "crates/sqlly-engines/src/tcp_keepalive.rs",
        Feature::DatabaseConnection,
    ),
    // Only in tests.
    (
        "crates/sqlly-engines/src/tds/test_server.rs",
        Feature::DatabaseConnection,
    ),
    // An HTTP reranker that no part of the app sets up: the search playground
    // reranks through `sqlly_ai::rerank`, which asks `outbound` itself.
    (
        "crates/sqlly-lance/src/search_modes.rs",
        Feature::AiEmbeddings,
    ),
    (
        "crates/sqlly-remote/src/transport/tls.rs",
        Feature::RelayConnection,
    ),
    (
        "crates/sqlly-services/src/cloud_auth/aws.rs",
        Feature::CloudSignIn,
    ),
    (
        "crates/sqlly-services/src/cloud_auth/azure.rs",
        Feature::CloudSignIn,
    ),
    (
        "crates/sqlly-services/src/cloud_auth/bigquery.rs",
        Feature::CloudSignIn,
    ),
    (
        "crates/sqlly-services/src/cloud_auth/databricks.rs",
        Feature::CloudSignIn,
    ),
    (
        "crates/sqlly-services/src/cloud_auth/redshift.rs",
        Feature::CloudSignIn,
    ),
    (
        "crates/sqlly-services/src/cloud_auth/snowflake.rs",
        Feature::CloudSignIn,
    ),
    // Syslog asks `admit`; the webhook has a guarded client.
    (
        "crates/sqlly-services/src/audit_trail/forward.rs",
        Feature::AuditCopies,
    ),
    // Asks `admit` for the mail server.
    (
        "crates/sqlly-services/src/delivery/email.rs",
        Feature::Webhooks,
    ),
    // The name lookup inside its guarded client, which offline mode skips.
    (
        "crates/sqlly-services/src/delivery/webhook.rs",
        Feature::Webhooks,
    ),
    // The same.
    (
        "crates/sqlly-services/src/media_lab/remote.rs",
        Feature::MediaFetch,
    ),
    // Asks `admit` for every address it probes.
    (
        "crates/sqlly-services/src/security/azure_arc_reach.rs",
        Feature::CloudDiscovery,
    ),
    // The browser sign-in's own answer page on this computer.
    (
        "crates/sqlly-services/src/security/browser_signin.rs",
        Feature::CloudSignIn,
    ),
    (
        "crates/sqlly-services/src/security/loopback_redirect.rs",
        Feature::CloudSignIn,
    ),
    (
        "crates/sqlly-services/src/security/pg_oauth.rs",
        Feature::CloudSignIn,
    ),
    // Asks `admit`, whose rule lets it through: without the vault a connection
    // whose password is kept there cannot open, so it is treated as the cloud
    // sign-in of a connection is. The vault gets a sign-in and the name of a
    // secret, never a query or a row.
    (
        "crates/sqlly-services/src/vault/http.rs",
        Feature::SecretManager,
    ),
    ("crates/sqlly-ssrs/src/http.rs", Feature::ReportServer),
];

/// Files that start other programs. `None`: the program contacts no host for
/// SQLLY (system tools, local git, or the user's own editor, terminal and
/// browser, opened by a click).
const PROGRAM_FILES: &[(&str, Option<Feature>)] = &[
    ("apps/cli/src/agent/profiler.rs", None),
    ("apps/cli/src/retrieval_project_cmd.rs", None),
    // A job's own `sqlly-cli` step, which asks the switch itself.
    ("apps/cli/src/workbench_cmd/jobs/host.rs", None),
    ("apps/gpui/src/app/files.rs", None),
    ("apps/gpui/src/azure_keyring.rs", None),
    ("apps/gpui/src/browser_open.rs", None),
    // The Azure CLI gives the sign-in of a connection.
    (
        "apps/gpui/src/entra_credential_flow.rs",
        Some(Feature::CloudSignIn),
    ),
    ("apps/gpui/src/external_editor.rs", None),
    // Starts Ollama on this computer; downloads go through the guarded client.
    ("apps/gpui/src/fim_completion.rs", None),
    ("apps/gpui/src/fim_hardware.rs", None),
    // Its tests start the test program again.
    ("apps/gpui/src/fs_safe.rs", None),
    ("apps/gpui/src/general_feedback.rs", None),
    ("apps/gpui/src/icloud_sync/location.rs", None),
    (
        "apps/gpui/src/kube_discovery.rs",
        Some(Feature::CloudDiscovery),
    ),
    ("apps/gpui/src/library_git.rs", None),
    ("apps/gpui/src/local_cli_agent.rs", Some(Feature::AgentCli)),
    ("apps/gpui/src/mcp_settings.rs", Some(Feature::McpServers)),
    ("apps/gpui/src/notification_center.rs", None),
    ("apps/gpui/src/preferences_ui/advanced.rs", None),
    ("apps/gpui/src/query_version_history.rs", None),
    ("apps/gpui/src/reveal_path.rs", None),
    ("apps/gpui/src/self_update.rs", None),
    ("apps/gpui/src/store.rs", None),
    ("apps/gpui/src/terminal_launch.rs", None),
    // Both start SQLly's own command line, which asks the switch itself.
    ("apps/gpui/src/workbench/agent_hub/mod.rs", None),
    ("apps/gpui/src/workbench/jobs/mod.rs", None),
    ("crates/sqlly-core/src/open_files.rs", None),
    (
        "crates/sqlly-engines/src/ssh/kube.rs",
        Some(Feature::DatabaseConnection),
    ),
    (
        "crates/sqlly-engines/src/ssh/ssm.rs",
        Some(Feature::DatabaseConnection),
    ),
    ("crates/sqlly-engines/src/ssh/tunnel.rs", None),
    ("crates/sqlly-lang/src/tokenizer/indexer.rs", None),
    // The same as `entra_credential_flow.rs`.
    (
        "crates/sqlly-services/src/cloud_auth/azure.rs",
        Some(Feature::CloudSignIn),
    ),
    ("crates/sqlly-services/src/dacpac/host.rs", None),
    ("crates/sqlly-services/src/delivery/desktop.rs", None),
    (
        "crates/sqlly-services/src/native_dump.rs",
        Some(Feature::DatabaseConnection),
    ),
    // A test makes a pipe with `mkfifo`.
    ("crates/sqlly-services/src/safe_output.rs", None),
    // A test starts the test program again.
    ("crates/sqlly-services/src/spend/mod.rs", None),
    ("crates/sqlly-services/src/tool_discovery.rs", None),
    // `op` and `az` read the password of a connection; see `vault/http.rs`.
    (
        "crates/sqlly-services/src/vault/tool.rs",
        Some(Feature::SecretManager),
    ),
    ("crates/sqlly-testkit/src/container.rs", None),
];

/// Which crates may depend on something that talks to a network. A usage or
/// crash reporting library would show up here first.
const NETWORK_CRATES: &[(&str, &[&str])] = &[
    ("apps/cli", &["reqwest"]),
    ("apps/gpui", &["reqwest"]),
    ("crates/sqlly-ai", &["reqwest"]),
    (
        "crates/sqlly-diagram-transport-remote",
        &["tokio-tungstenite"],
    ),
    ("crates/sqlly-docstore", &["mongodb", "reqwest", "scylla"]),
    (
        "crates/sqlly-engines",
        &[
            "mysql_async",
            "redis",
            "reqwest",
            "russh",
            "tiberius",
            "tokio-postgres",
        ],
    ),
    ("crates/sqlly-lance", &["lancedb", "reqwest"]),
    ("crates/sqlly-remote", &["reqwest"]),
    (
        "crates/sqlly-services",
        &[
            "aws-config",
            "aws-credential-types",
            "aws-runtime",
            "aws-sigv4",
            "aws-types",
            "lancedb",
            "reqwest",
            "tokio-tungstenite",
        ],
    ),
    ("crates/sqlly-ssrs", &["hyper", "hyper-util"]),
];

const WATCHED_CRATES: &[&str] = &[
    "attohttpc",
    "curl",
    "firestore",
    "h2",
    "hyper",
    "hyper-util",
    "isahc",
    "lancedb",
    "lettre",
    "libsql",
    "mongodb",
    "mysql_async",
    "object_store",
    "opentelemetry-otlp",
    "posthog-rs",
    "quinn",
    "redis",
    "reqwest",
    "russh",
    "scylla",
    "self_update",
    "sentry",
    "surf",
    "tiberius",
    "tokio-postgres",
    "tokio-tungstenite",
    "tonic",
    "tungstenite",
    "ureq",
];
const WATCHED_PREFIXES: &[&str] = &["aws-", "azure", "gcloud", "google-cloud", "opentelemetry"];

/// Separate server programs with their own documentation, not the app.
const SERVERS: &[&str] = &["bridge", "relay"];

fn client_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn packages() -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    for group in ["apps", "crates"] {
        for entry in std::fs::read_dir(client_dir().join(group)).expect("source tree") {
            let path = entry.expect("entry").path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() && !SERVERS.contains(&name.as_str()) {
                found.push((format!("{group}/{name}"), path));
            }
        }
    }
    found
}

/// The Swift files linked into the app that can contact a host, and what for.
const SWIFT_FILES: &[(&str, Feature)] = &[(
    "apps/gpui/native/macos/SqllyAppStore.swift",
    Feature::AppStore,
)];

/// Ways for Swift code to contact a host, or to have macOS do it.
const SWIFT_NETWORK: &[&str] = &[
    "import StoreKit",
    "import Network",
    "import CloudKit",
    "import WebKit",
    "URLSession",
    "NWConnection",
    "contentsOf: URL",
];

fn sources(dir: &Path, name: &str, ending: &str, out: &mut Vec<(String, String)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.expect("entry").path();
        let name = format!("{name}/{}", path.file_name().unwrap().to_string_lossy());
        if path.is_dir() {
            sources(&path, &name, ending, out);
        } else if name.ends_with(ending) {
            out.push((name, std::fs::read_to_string(&path).expect("source")));
        }
    }
}

fn all_sources() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, path) in packages() {
        sources(&path.join("src"), &format!("{name}/src"), ".rs", &mut out);
    }
    assert!(out.len() > 500, "the source tree was not found");
    out
}

fn mentions(source: &str, patterns: &[&str]) -> bool {
    source
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .any(|line| patterns.iter().any(|pattern| line.contains(pattern)))
}

/// This file spells the patterns out.
const SELF: &str = "crates/sqlly-services/src/ai_privacy/coverage.rs";

fn files_with(patterns: &[&str]) -> BTreeSet<String> {
    all_sources()
        .into_iter()
        // A `tests.rs` is never in the app.
        .filter(|(name, _)| name != SELF && !name.ends_with("/tests.rs"))
        .filter(|(_, source)| mentions(source, patterns))
        .map(|(name, _)| name)
        .collect()
}

#[test]
fn every_network_client_is_listed() {
    let listed: BTreeSet<String> = NETWORK_FILES.iter().map(|(f, _)| f.to_string()).collect();
    assert_eq!(listed.len(), NETWORK_FILES.len(), "a file is listed twice");
    let found = files_with(NETWORK);
    let new: Vec<_> = found.difference(&listed).collect();
    assert!(
        new.is_empty(),
        "these open connections that offline mode cannot stop: {new:?}. \
         Use sqlly_ai::outbound::Client, or add them to NETWORK_FILES in ai_privacy/coverage.rs"
    );
    let gone: Vec<_> = listed.difference(&found).collect();
    assert!(gone.is_empty(), "no longer needed in the list: {gone:?}");
}

#[test]
fn swift_code_that_contacts_a_host_is_listed() {
    let mut files = Vec::new();
    let native = "apps/gpui/native";
    sources(&client_dir().join(native), native, ".swift", &mut files);
    let found: BTreeSet<&str> = files
        .iter()
        .filter(|(_, source)| mentions(source, SWIFT_NETWORK))
        .map(|(name, _)| name.as_str())
        .collect();
    let listed: BTreeSet<&str> = SWIFT_FILES.iter().map(|(file, _)| *file).collect();
    assert_eq!(found, listed, "say on the Privacy page what it contacts");
}

#[test]
fn every_started_program_is_listed() {
    let listed: BTreeSet<String> = PROGRAM_FILES.iter().map(|(f, _)| f.to_string()).collect();
    let found = files_with(PROGRAMS);
    let new: Vec<_> = found.difference(&listed).collect();
    assert!(
        new.is_empty(),
        "these start programs: {new:?}. Add each to PROGRAM_FILES in ai_privacy/coverage.rs, \
         with None if it contacts no host. If it does, ask permit_program first"
    );
    let sources = all_sources();
    for (file, feature) in PROGRAM_FILES {
        let gated = matches!(
            feature,
            Some(Feature::CloudDiscovery | Feature::AgentCli | Feature::McpServers)
        );
        let source = sources.iter().find(|(name, _)| name == file);
        let source = &source.unwrap_or_else(|| panic!("{file} is gone")).1;
        assert_eq!(gated, source.contains("permit_program("), "{file}");
    }
}

/// These do not go through the guarded client, or not only. Within each
/// function the question comes before the first step that reaches out.
#[test]
fn what_connects_itself_asks_first() {
    let sources = all_sources();
    for (file, function, ask, act) in [
        (
            "apps/gpui/src/local_cli_agent.rs",
            "pub async fn health_check(",
            "permit_program(",
            "Command::new(",
        ),
        (
            "apps/gpui/src/app_store.rs",
            "pub fn load_product(",
            "permitted(HAS_STORE_KIT)",
            "ffi::product(",
        ),
        (
            "apps/gpui/src/app_store.rs",
            "pub fn purchase(",
            "permitted(HAS_STORE_KIT)",
            "ffi::purchase(",
        ),
        (
            "apps/gpui/src/app_store.rs",
            "pub fn restore(",
            "permitted(HAS_STORE_KIT)",
            "ffi::restore(",
        ),
        (
            "crates/sqlly-services/src/audit_trail/forward.rs",
            "async fn send(",
            "admit(Feature::AuditCopies",
            "connect_tls_with(target",
        ),
        (
            "crates/sqlly-services/src/delivery/email.rs",
            "async fn connect(",
            "admit(Feature::Webhooks",
            "lookup_host(",
        ),
        (
            "crates/sqlly-services/src/vault/http.rs",
            "async fn send(",
            "permit(provider",
            ".execute(request)",
        ),
        (
            "crates/sqlly-services/src/vault/tool.rs",
            "async fn run(",
            "http::permit(provider",
            "Command::new(",
        ),
        (
            "crates/sqlly-services/src/lakehouse/session.rs",
            "async fn browse(",
            "permit_storage(",
            ".credential(",
        ),
        (
            "crates/sqlly-services/src/lakehouse/session.rs",
            "async fn connect(",
            "permit_storage(",
            ".credential(",
        ),
        (
            "crates/sqlly-engines/src/duckdb/local_store/lake.rs",
            "fn load_extension(",
            "extension_downloads_allowed()",
            "load_statement(",
        ),
        (
            "crates/sqlly-engines/src/duckdb/local_store/lake.rs",
            "fn set_secret(",
            "hold_offline(",
            ".execute_batch(",
        ),
        (
            "crates/sqlly-engines/src/duckdb/local_store/lake.rs",
            "fn set_view(",
            "hold_offline(",
            ".execute_batch(",
        ),
        (
            "crates/sqlly-engines/src/duckdb/local_store/lake.rs",
            "fn query_lake(",
            "hold_offline(",
            ".execute_batch(",
        ),
    ] {
        let source = &sources
            .iter()
            .find(|(name, _)| name == file)
            .unwrap_or_else(|| panic!("{file} is gone"))
            .1;
        let start = source
            .find(function)
            .unwrap_or_else(|| panic!("{file}: {function} is gone"));
        let body = &source[start..];
        let acts = body
            .find(act)
            .unwrap_or_else(|| panic!("{file}: {act} is gone"));
        assert!(
            body[..acts].contains(ask),
            "{file}: {function} must ask before {act}"
        );
    }
}

/// The engine behind a relay has its own AI provider: every question handed to
/// it asks the switch first.
#[test]
fn questions_for_the_remote_engine_ask_first() {
    let source =
        std::fs::read_to_string(client_dir().join("crates/sqlly-services/src/remote/catalog.rs"))
            .expect("source");
    for method in [
        "build_ai_cache",
        "review_sql",
        "summarize_query",
        "build_embeddings",
        "ask_schema",
        "search_schema",
        "generate_sql",
    ] {
        let start = source.find(&format!("async fn {method}(")).expect(method);
        let body = &source[start..];
        let asked = body.find("permit_ai(").expect(method);
        let sent = body.find(".report_request(").expect(method);
        assert!(asked < sent, "{method} must call permit_ai before it sends");
    }
}

/// Opening a relayed connection keeps working offline, as the page says.
#[test]
fn the_calls_that_open_a_relay_count_as_a_connection() {
    let source =
        std::fs::read_to_string(client_dir().join("apps/gpui/src/store.rs")).expect("source");
    // The editor shows the same lists without opening anything.
    for (call, feature) in [
        ("list_relay_devices", "Account"),
        ("list_relay_pairs", "Account"),
        ("register_app_noise_key", "RelayConnection"),
        ("list_relay_endpoints", "RelayConnection"),
        ("get_relay_token", "RelayConnection"),
        ("relay_pairs_to_connect", "RelayConnection"),
    ] {
        let start = source.find(&format!("async fn {call}(")).expect(call);
        let client = &source[start..];
        let at = client.find("shared_http_client(").expect(call);
        assert!(
            client[at..].starts_with(&format!("shared_http_client(Feature::{feature})")),
            "{call} must count as {feature}"
        );
    }
}

/// Text for a model goes out through the one call that can show it first.
#[test]
fn every_model_request_can_be_previewed() {
    let mut senders = 0;
    for (name, source) in all_sources() {
        if name == SELF || name == "crates/sqlly-ai/src/outbound.rs" {
            continue;
        }
        let builds_model_client = Feature::ALL.iter().any(|feature| {
            feature.is_model_call() && source.contains(&format!("Client::new(Feature::{feature:?}"))
        });
        if builds_model_client {
            senders += 1;
            assert!(source.contains("send_to_model("), "{name}");
        }
    }
    assert!(senders >= 6, "found only {senders}");
}

#[test]
fn no_crate_gains_a_network_library_unnoticed() {
    for (name, path) in packages() {
        let Ok(manifest) = std::fs::read_to_string(path.join("Cargo.toml")) else {
            continue;
        };
        let used: BTreeSet<&str> = manifest
            .lines()
            .filter_map(|line| line.split(['=', '.']).next())
            .map(|word| word.trim().trim_matches('"'))
            .filter(|word| {
                WATCHED_CRATES.contains(word)
                    || WATCHED_PREFIXES.iter().any(|start| word.starts_with(start))
            })
            .collect();
        let allowed: BTreeSet<&str> = NETWORK_CRATES
            .iter()
            .filter(|(krate, _)| *krate == name)
            .flat_map(|(_, libraries)| libraries.iter().copied())
            .collect();
        let new: Vec<_> = used.difference(&allowed).collect();
        assert!(
            new.is_empty(),
            "{name} now depends on {new:?}: say what it contacts, then list it here"
        );
    }
}
