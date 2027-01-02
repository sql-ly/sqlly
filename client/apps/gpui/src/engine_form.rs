use sqlly_core::{AuthenticationType, DatabaseType};

/// Engines the desktop app can connect to with its bundled native drivers. The
/// first thirteen are first-party; the rest are wire-compatible labels grouped
/// by family (see `DatabaseType::compatible_with`).
pub const SELECTABLE_ENGINES: [DatabaseType; 46] = [
    DatabaseType::SqlServer,
    DatabaseType::AzureSqlDatabase,
    DatabaseType::Postgres,
    DatabaseType::MySql,
    DatabaseType::MariaDb,
    DatabaseType::Sqlite,
    DatabaseType::LibSql,
    DatabaseType::DuckDb,
    DatabaseType::Lance,
    DatabaseType::LanceDb,
    DatabaseType::ClickHouse,
    DatabaseType::Oracle,
    DatabaseType::Kusto,
    DatabaseType::AnalysisServices,
    DatabaseType::Redis,
    DatabaseType::Snowflake,
    DatabaseType::BigQuery,
    DatabaseType::Databricks,
    DatabaseType::Redshift,
    DatabaseType::MongoDb,
    DatabaseType::DynamoDb,
    DatabaseType::Firestore,
    DatabaseType::CosmosDb,
    DatabaseType::Cassandra,
    DatabaseType::Qdrant,
    DatabaseType::Pinecone,
    DatabaseType::CockroachDb,
    DatabaseType::YugabyteDb,
    DatabaseType::AmazonAuroraPostgres,
    DatabaseType::AmazonRdsPostgres,
    DatabaseType::AzurePostgresFlexible,
    DatabaseType::CloudSqlPostgres,
    DatabaseType::Neon,
    DatabaseType::Supabase,
    DatabaseType::WarehousePg,
    DatabaseType::AmazonAurora,
    DatabaseType::AmazonRds,
    DatabaseType::AzureMySqlFlexible,
    DatabaseType::CloudSqlMySql,
    DatabaseType::PlanetScale,
    DatabaseType::TiDb,
    DatabaseType::Valkey,
    DatabaseType::KeyDb,
    DatabaseType::DragonflyDb,
    DatabaseType::AmazonElastiCache,
    DatabaseType::AmazonMemoryDb,
];

pub fn label_for(engine: DatabaseType) -> String {
    let key = match engine.compatible_with() {
        Some(DatabaseType::Postgres) => "connections.editor.engine_postgresql_compatible",
        Some(DatabaseType::MySql) => "connections.editor.engine_mysql_compatible",
        Some(DatabaseType::Redis) => "connections.editor.engine_redis_compatible",
        _ => return engine.display_name().to_string(),
    };
    crate::localization::format(key, &[("engine_name", engine.display_name())])
}

pub fn connection_engine_supported(engine: DatabaseType) -> bool {
    SELECTABLE_ENGINES.contains(&engine)
        && sqlly_core::release::is_engine_released(engine)
        && (cfg!(not(target_arch = "wasm32")) || !(engine.is_lance() || engine.is_document_store()))
}

fn selectable_engines() -> impl Iterator<Item = DatabaseType> {
    SELECTABLE_ENGINES
        .into_iter()
        .filter(|engine| connection_engine_supported(*engine))
}

pub fn labels() -> Vec<String> {
    selectable_engines().map(label_for).collect()
}

/// What an engine-picker entry stands for: one engine, or the Redis-family
/// "Auto-detect" entry that resolves the flavor from the host name and the
/// server (see [`sqlly_core::redis_flavor`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineChoice {
    AutoDetect,
    Engine(DatabaseType),
}

pub fn auto_detect_label() -> String {
    crate::localization::text("connections.editor.engine_redis_auto_detect")
}

/// The engine picker's entries: [`labels`] with the Redis-family
/// Auto-detect entry heading the Redis-compatible group.
pub fn picker_labels() -> Vec<String> {
    let mut labels = labels();
    let at = selectable_engines()
        .position(|engine| engine.compatible_with() == Some(DatabaseType::Redis))
        .unwrap_or(labels.len());
    labels.insert(at, auto_detect_label());
    labels
}

/// The picker entry a confirmed label names.
pub fn choice_from_label(label: &str) -> Option<EngineChoice> {
    if label == auto_detect_label() {
        return Some(EngineChoice::AutoDetect);
    }
    from_label(label).map(EngineChoice::Engine)
}

/// The label the picker shows for a profile's engine.
pub fn picker_label(engine: DatabaseType, auto_detect: bool) -> String {
    if auto_detect && engine.is_command_engine() {
        auto_detect_label()
    } else {
        label_for(engine)
    }
}

/// The flavor an Auto-detect profile holds while it is edited: the managed
/// service its host names, else what an earlier connect detected (`current`
/// when it is a self-hosted flavor), else plain Redis.
pub fn auto_detect_engine(server: &str, current: DatabaseType) -> DatabaseType {
    if let Some(service) = sqlly_core::redis_flavor::from_host(server) {
        return service;
    }
    match current {
        DatabaseType::Valkey | DatabaseType::KeyDb | DatabaseType::DragonflyDb => current,
        _ => DatabaseType::Redis,
    }
}

/// The TLS mode after Auto-detect lands on `next`: arriving on a managed
/// AWS cache lifts a disabled mode to Require (MemoryDB, ElastiCache
/// Serverless and IAM sign-in all need TLS); any mode the user chose that
/// already encrypts stays.
pub fn tls_after_auto_detect(
    mode: sqlly_core::TlsMode,
    previous: DatabaseType,
    next: DatabaseType,
) -> sqlly_core::TlsMode {
    let aws = matches!(
        next,
        DatabaseType::AmazonElastiCache | DatabaseType::AmazonMemoryDb
    );
    if aws && next != previous && mode == sqlly_core::TlsMode::Disable {
        sqlly_core::TlsMode::Require
    } else {
        mode
    }
}

/// The dim line under the picker while Auto-detect is chosen: the flavor
/// detected so far, or what will be detected on connect.
pub fn auto_detect_hint(engine: DatabaseType) -> String {
    if engine == DatabaseType::Redis {
        return crate::localization::text("connections.editor.engine_auto_detect_hint");
    }
    let key = if engine.requires_tls() {
        "connections.editor.engine_auto_detected_tls"
    } else {
        "connections.editor.engine_auto_detected"
    };
    crate::localization::format(key, &[("engine_name", engine.display_name())])
}

/// The engine a picker label names (the localized [`label_for`] text, or
/// the bare display name).
pub fn from_label(label: &str) -> Option<DatabaseType> {
    selectable_engines()
        .find(|engine| label_for(*engine) == label || engine.display_name() == label)
}

pub fn default_port(engine: DatabaseType) -> u16 {
    match engine {
        DatabaseType::CockroachDb => 26257,
        DatabaseType::YugabyteDb => 5433,
        DatabaseType::TiDb => 4000,
        DatabaseType::ClickHouse => 8123,
        DatabaseType::Oracle => 1521,
        // sqld's port; a pasted libsql:// or https:// URL sets 443 itself.
        DatabaseType::LibSql => 8080,
        DatabaseType::Sqlite
        | DatabaseType::DuckDb
        | DatabaseType::Lance
        | DatabaseType::LanceDb => 0,
        // The cluster URI carries the address; HTTPS is implied.
        DatabaseType::Kusto
        | DatabaseType::AnalysisServices
        | DatabaseType::Snowflake
        | DatabaseType::BigQuery
        | DatabaseType::Databricks => 443,
        DatabaseType::Redshift => 5439,
        DatabaseType::MongoDb => 27017,
        DatabaseType::Cassandra => 9042,
        // The REST port; gRPC is 6334.
        DatabaseType::Qdrant => 6333,
        DatabaseType::DynamoDb
        | DatabaseType::Firestore
        | DatabaseType::CosmosDb
        | DatabaseType::Pinecone => 443,
        other => match other.compatible_with().unwrap_or(other) {
            DatabaseType::Postgres => 5432,
            DatabaseType::MySql | DatabaseType::MariaDb => 3306,
            DatabaseType::Redis => 6379,
            _ => 1433,
        },
    }
}

/// Cloud warehouses that bill for running compute or scanned data. They sign
/// in through [`crate::connection_editor_warehouse`], and nothing in the app
/// may query them on a timer or behind the user's back.
pub fn is_warehouse(engine: DatabaseType) -> bool {
    is_http_warehouse(engine) || engine == DatabaseType::Redshift
}

/// The warehouses reached over HTTPS at a fixed port. Redshift is the one
/// that speaks a wire protocol.
pub fn is_http_warehouse(engine: DatabaseType) -> bool {
    matches!(
        engine,
        DatabaseType::Snowflake | DatabaseType::BigQuery | DatabaseType::Databricks
    )
}

/// Engines that open a local file or directory instead of dialing a server:
/// no port, no credentials, the Server field holds the path.
pub fn is_file_engine(engine: DatabaseType) -> bool {
    matches!(
        engine,
        DatabaseType::Sqlite | DatabaseType::DuckDb | DatabaseType::Lance | DatabaseType::LanceDb
    )
}

pub fn lance_directory_label(engine: DatabaseType) -> Option<String> {
    let key = match engine {
        DatabaseType::Lance => "lance.connection.raw_directory_label",
        DatabaseType::LanceDb => "lance.connection.embedded_directory_label",
        _ => return None,
    };
    Some(crate::localization::text(key))
}

/// The Read-only checkbox on a local Lance connection (its Select-only flag).
pub fn lance_read_only_label() -> String {
    crate::localization::text("lance.connection.read_only_label")
}

pub fn lance_read_only_note() -> String {
    crate::localization::text("lance.connection.read_only_note")
}

/// Catalog key for the Notes placeholder. Lance datasets and LanceDB
/// databases are data locations (a folder, a bucket, a managed database),
/// so the server wording ("who owns this server") does not fit them.
/// The translated Notes placeholder for the engine kind (see [`notes_placeholder_key`]).
pub fn notes_placeholder_text(lance: bool, management: bool) -> String {
    crate::localization::text(notes_placeholder_key(lance, management))
}

pub fn notes_placeholder_key(lance: bool, management: bool) -> &'static str {
    match (lance, management) {
        (false, false) => "connections.editor.notes_placeholder",
        (true, false) => "connections.editor.notes_placeholder_lance",
        (false, true) => "connections.management.notes_placeholder",
        (true, true) => "connections.management.notes_placeholder_lance",
    }
}

pub fn lance_browse_button_label() -> String {
    crate::localization::text("lance.connection.browse_button")
}

pub fn lance_read_only_breadcrumb() -> String {
    crate::localization::text("lance.table.read_only_breadcrumb")
}

pub fn lance_write_enabled_breadcrumb() -> String {
    crate::localization::text("lance.table.write_enabled_breadcrumb")
}

pub fn lance_write_enabled_note() -> String {
    crate::localization::text("lance.connection.write_enabled_note")
}

/// Shown under a cloud Lance location: what the field accepts.
pub fn lance_location_hint() -> String {
    crate::localization::text("lance.cloud_form.location_hint")
}

/// Engines addressed by a whole web address, with no separate port: an Azure
/// Data Explorer cluster URI, or a semantic model's workspace or endpoint.
pub fn uses_cluster_uri(engine: DatabaseType) -> bool {
    engine.is_kql() || engine.is_dax()
}

/// The shape of an Azure Data Explorer cluster URI, quoted in the invalid
/// Cluster URI message.
pub const CLUSTER_URI_SHAPE: &str = "https://<cluster>.<region>.kusto.windows.net";

/// Example text in the Server / Cluster URI field.
pub fn server_placeholder(engine: DatabaseType) -> &'static str {
    // Lance's "server" field is a directory, not a host name.
    if engine == DatabaseType::Lance {
        "/path/to/dataset.lance"
    } else if engine == DatabaseType::LanceDb {
        "/path/to/lancedb"
    } else if is_file_engine(engine) {
        "/path/to/database.db"
    } else if engine.is_dax() {
        "powerbi://api.powerbi.com/v1.0/myorg/My%20Workspace"
    } else if uses_cluster_uri(engine) {
        "https://mycluster.westeurope.kusto.windows.net"
    } else if engine == DatabaseType::ClickHouse {
        "service.region.clickhouse.cloud"
    } else {
        match engine {
            DatabaseType::Snowflake => "myorg-account.snowflakecomputing.com",
            DatabaseType::BigQuery => BIGQUERY_HOST,
            DatabaseType::Databricks => "dbc-a1b2.cloud.databricks.com",
            DatabaseType::Redshift => "my-cluster.abc123.us-east-1.redshift.amazonaws.com",
            DatabaseType::MongoDb => "mongodb+srv://cluster0.example.mongodb.net/?authSource=admin",
            DatabaseType::DynamoDb => "dynamodb.us-east-1.amazonaws.com",
            DatabaseType::Firestore => FIRESTORE_HOST,
            DatabaseType::CosmosDb => "https://myaccount.documents.azure.com",
            DatabaseType::Cassandra => "cassandra1.example.com,cassandra2.example.com",
            DatabaseType::Qdrant => "https://my-cluster.cloud.qdrant.io",
            DatabaseType::Pinecone => PINECONE_HOST,
            _ => "server.example.com",
        }
    }
}

/// The one host BigQuery's API has; the forms fill it in.
pub const BIGQUERY_HOST: &str = "bigquery.googleapis.com";

/// Google's one Firestore host and Pinecone's control plane, which names the
/// host of every index. A local emulator is typed over them.
const FIRESTORE_HOST: &str = "firestore.googleapis.com";
const PINECONE_HOST: &str = "api.pinecone.io";

/// The Server text after the engine changes: the only host a service has is
/// filled in, and cleared again when leaving. `None` keeps the text.
pub fn server_after_engine_change(current: &str, next: DatabaseType) -> Option<&'static str> {
    let current = current.trim();
    let host = match next {
        DatabaseType::BigQuery => BIGQUERY_HOST,
        DatabaseType::Firestore => FIRESTORE_HOST,
        DatabaseType::Pinecone => PINECONE_HOST,
        _ => {
            return [BIGQUERY_HOST, FIRESTORE_HOST, PINECONE_HOST]
                .contains(&current)
                .then_some("");
        }
    };
    (current != host).then_some(host)
}

/// Whether the Azure server picker belongs beside the Server field of a
/// Microsoft Entra sign-in. It lists Azure SQL servers only.
pub fn offers_azure_sql_servers(engine: DatabaseType) -> bool {
    !uses_cluster_uri(engine) && !engine.is_command_engine() && !engine.is_document_store()
}

/// Catalog keys of the labels over the two sign-in fields; `None` leaves the
/// field out because the store has nothing to put there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignInFields {
    pub user: Option<&'static str>,
    pub secret: Option<&'static str>,
}

/// The sign-in fields of `engine`, with the calling form's own wording for a
/// user name and password.
pub fn sign_in_fields(
    engine: DatabaseType,
    user: &'static str,
    password: &'static str,
) -> SignInFields {
    let (user, secret) = match engine {
        DatabaseType::DynamoDb => (
            Some("connections.editor.access_key_id_label"),
            Some("connections.editor.secret_access_key_label"),
        ),
        DatabaseType::CosmosDb => (None, Some("connections.editor.account_key_label")),
        DatabaseType::Qdrant | DatabaseType::Pinecone => {
            (None, Some("connections.editor.api_key_label"))
        }
        DatabaseType::Firestore => (None, None),
        _ => (Some(user), Some(password)),
    };
    SignInFields { user, secret }
}

pub fn store_aws_hint() -> String {
    crate::localization::text("connections.editor.dynamodb_aws_hint")
}

/// What a document or vector store wants in its fields, in a sentence or two.
pub fn store_note(engine: DatabaseType) -> Option<String> {
    let key = match engine {
        DatabaseType::MongoDb => "connections.editor.engine_note_mongodb",
        DatabaseType::DynamoDb => "connections.editor.engine_note_dynamodb",
        DatabaseType::Firestore => "connections.editor.engine_note_firestore",
        DatabaseType::CosmosDb => "connections.editor.engine_note_cosmosdb",
        DatabaseType::Cassandra => "connections.editor.engine_note_cassandra",
        DatabaseType::Qdrant => "connections.editor.engine_note_qdrant",
        DatabaseType::Pinecone => "connections.editor.engine_note_pinecone",
        _ => return None,
    };
    Some(crate::localization::text(key))
}

/// Whether the editor lists the SSH tunnel, Kubernetes and AWS Session
/// Manager sections for `engine`. Azure Data Explorer speaks HTTPS to a
/// cluster URI and none of them apply, so the sections are left out rather
/// than shown as "not available".
pub fn shows_transport_sections(engine: DatabaseType) -> bool {
    !uses_cluster_uri(engine) && !engine.is_lance() && !is_http_warehouse(engine)
}

/// Whether the Database field offers the "all databases" tick. Azure Data
/// Explorer queries one database at a time, so it does not.
pub fn offers_all_databases(engine: DatabaseType) -> bool {
    !uses_cluster_uri(engine)
}

/// Engines whose SQL Login may leave the user name blank, because the server
/// accepts a connection without one: file engines (no credentials at all),
/// the Redis family (a blank user is the `default` user and no `AUTH` is sent
/// without a password) and ClickHouse (a blank user signs in as `default`).
/// The SQL Server, PostgreSQL, MySQL and Oracle protocols all need a user.
pub fn user_name_optional(engine: DatabaseType) -> bool {
    is_file_engine(engine)
        || engine.is_command_engine()
        || engine.is_document_store()
        || engine.is_dax()
        || engine == DatabaseType::ClickHouse
}

/// Placeholder for the SQL Login user field: says the field may be left
/// blank where [`user_name_optional`], else shows a typical login.
pub fn sql_login_user_placeholder(engine: DatabaseType) -> String {
    if engine == DatabaseType::DynamoDb {
        return String::new();
    }
    if engine.is_document_store() {
        return crate::localization::text("connections.editor.optional_database_placeholder");
    }
    if user_name_optional(engine) {
        crate::localization::text("connections.editor.optional_user_placeholder")
    } else {
        "sa".to_string()
    }
}

/// The credentials-row note for a file engine.
pub fn file_engine_credentials_note(engine: DatabaseType) -> String {
    if engine == DatabaseType::DuckDb {
        return crate::localization::text("connections.editor.duckdb_credentials_note");
    }
    crate::localization::format(
        "connections.editor.file_engine_credentials_note",
        &[("engine_name", engine.display_name())],
    )
}

/// Placeholder for the Database field: Oracle needs a service name (or a
/// `SID:` prefixed SID) there, everywhere else it is optional.
pub fn database_placeholder(engine: DatabaseType) -> String {
    crate::localization::text(match engine {
        DatabaseType::Oracle => "connections.editor.oracle_database_placeholder",
        DatabaseType::Kusto => "connections.editor.kusto_database_placeholder",
        DatabaseType::AnalysisServices => "semantic_model.form.model_placeholder",
        DatabaseType::BigQuery => "warehouse.form.project_placeholder",
        DatabaseType::Databricks => "warehouse.form.catalog_placeholder",
        DatabaseType::Firestore => "connections.editor.firestore_database_placeholder",
        DatabaseType::DynamoDb => "connections.editor.dynamodb_database_placeholder",
        _ => "connections.editor.optional_database_placeholder",
    })
}

/// Catalog key of the masked secret field's placeholder: on a cluster-URI
/// engine that field only ever holds an access token, so it does not say
/// "password"; elsewhere it is the calling form's own `generic` wording.
pub fn secret_placeholder_key(engine: DatabaseType, generic: &'static str) -> &'static str {
    if engine.is_kql() {
        "connections.editor.kusto_token_placeholder"
    } else if matches!(
        engine,
        DatabaseType::DynamoDb
            | DatabaseType::CosmosDb
            | DatabaseType::Qdrant
            | DatabaseType::Pinecone
    ) {
        "connections.editor.store_key_placeholder"
    } else {
        generic
    }
}

/// What the Paste field accepts, as examples (technical forms, untranslated).
pub const GENERIC_PASTE_PLACEHOLDER: &str =
    "postgres://user@host:5432/db  ·  Server=…;Database=…  ·  jdbc:…";
/// [`GENERIC_PASTE_PLACEHOLDER`] for a cluster-URI engine.
pub const KUSTO_PASTE_PLACEHOLDER: &str = "https://dataexplorer.azure.com/clusters/help/databases/Samples  ·  Data Source=https://…;Initial Catalog=…";
/// [`GENERIC_PASTE_PLACEHOLDER`] for ClickHouse Cloud and self-hosted HTTP endpoints.
pub const CLICKHOUSE_PASTE_PLACEHOLDER: &str = "https://default:password@service.region.clickhouse.cloud:8443/default  ·  clickhouse://host:8123/default";

/// [`GENERIC_PASTE_PLACEHOLDER`] for MongoDB.
pub const MONGODB_PASTE_PLACEHOLDER: &str =
    "mongodb+srv://user:password@cluster0.example.mongodb.net/shop  ·  mongodb://localhost:27017";

/// [`GENERIC_PASTE_PLACEHOLDER`] for a semantic model.
pub const SEMANTIC_MODEL_PASTE_PLACEHOLDER: &str = "Data Source=powerbi://api.powerbi.com/v1.0/myorg/Workspace;Initial Catalog=Model  ·  https://app.powerbi.com/groups/…/datasets/…";

/// Example text in the Paste field for `engine`.
pub fn paste_placeholder(engine: DatabaseType) -> &'static str {
    if engine.is_dax() {
        SEMANTIC_MODEL_PASTE_PLACEHOLDER
    } else if uses_cluster_uri(engine) {
        KUSTO_PASTE_PLACEHOLDER
    } else if engine == DatabaseType::ClickHouse {
        CLICKHOUSE_PASTE_PLACEHOLDER
    } else if engine == DatabaseType::MongoDb {
        MONGODB_PASTE_PLACEHOLDER
    } else {
        GENERIC_PASTE_PLACEHOLDER
    }
}

/// Engines whose editors offer the four-way TLS mode select (plus CA file and
/// client certificate rows) instead of the two legacy checkboxes: everything
/// speaking the PostgreSQL or MySQL wire protocol, ClickHouse and libSQL
/// over HTTPS (same rustls configuration), and the Redis family
/// (`rediss://`). SQL Server keeps its checkboxes (tiberius TLS is
/// separate).
pub fn uses_tls_modes(engine: DatabaseType) -> bool {
    use sqlly_core::ConnectionKind;
    matches!(
        engine.connection_kind(),
        ConnectionKind::PostgresWire
            | ConnectionKind::MySqlWire
            | ConnectionKind::ClickHouseHttp
            | ConnectionKind::HranaHttp
            | ConnectionKind::Resp
            | ConnectionKind::RedshiftWire
            | ConnectionKind::DocStore
    )
}

/// Engines that sign in with a bearer token instead of a user name and
/// password: libSQL / Turso, and Azure Data Explorer (a pasted Entra access
/// token, the alternative to signing in with an account). The editor shows
/// one "Auth token" field.
pub fn uses_auth_token(engine: DatabaseType) -> bool {
    matches!(
        engine.connection_kind(),
        sqlly_core::ConnectionKind::HranaHttp | sqlly_core::ConnectionKind::KustoHttp
    )
}

/// Engines whose connection editor shows the key-browser delimiter field:
/// the Redis family, whose "schema" is the naming convention of its keys.
pub fn uses_key_delimiter(engine: DatabaseType) -> bool {
    engine.is_command_engine()
}

/// The editor's TLS state — `(mode, encrypt, trust_server_certificate)` —
/// after a pasted connection string is applied over `current`. An explicit
/// mode in the string wins (`sslmode=verify-ca`, `rediss://` meaning
/// Require, `redis://` meaning Disable). A `rediss://` paste never lowers a
/// form that already verifies the certificate (Verify CA / Verify full):
/// the scheme only says "TLS", so the stronger setting the user chose
/// stays.
pub fn tls_after_paste(
    current: (sqlly_core::TlsMode, bool, bool),
    parsed: &sqlly_core::ParsedConnectionUrl,
) -> (sqlly_core::TlsMode, bool, bool) {
    use sqlly_core::TlsMode;
    let (mut mode, mut encrypt, mut trust) = current;
    let verifying = matches!(current.0, TlsMode::VerifyCa | TlsMode::VerifyFull);
    if parsed.engine.is_command_engine() && verifying && parsed.tls_mode == Some(TlsMode::Require) {
        return current;
    }
    if let Some(e) = parsed.encrypt {
        encrypt = e;
        // Keep the select coherent with the legacy flag when the string
        // carried no explicit sslmode word.
        mode = if e {
            TlsMode::VerifyFull
        } else {
            TlsMode::Disable
        };
    }
    if let Some(t) = parsed.trust_server_certificate {
        trust = t;
    }
    if let Some(explicit) = parsed.tls_mode {
        mode = explicit;
        (encrypt, trust) = explicit.legacy_flags();
    }
    (mode, encrypt, trust)
}

pub fn derived_connection_name(parsed: &sqlly_core::ParsedConnectionUrl) -> String {
    if let Some(database) = &parsed.database {
        if parsed.server.is_empty() {
            database.clone()
        } else {
            format!("{database} @ {}", parsed.server)
        }
    } else if !parsed.server.is_empty() {
        parsed.server.clone()
    } else {
        crate::localization::text("connections.editor.derived_connection_name")
    }
}

/// When switching to a TLS-required engine, keep encryption enabled.
pub fn encrypt_after_engine_change(current: bool, next: DatabaseType) -> bool {
    current || next.requires_tls()
}

pub fn authentication_supported(engine: DatabaseType, auth: &AuthenticationType) -> bool {
    match auth {
        AuthenticationType::SqlLogin { .. } => {
            !is_file_engine(engine) && !uses_auth_token(engine) && !is_http_warehouse(engine)
        }
        AuthenticationType::AuthToken { .. } => {
            uses_auth_token(engine)
                || matches!(engine, DatabaseType::Snowflake | DatabaseType::Databricks)
        }
        AuthenticationType::Warehouse(auth) => auth.supports(engine),
        AuthenticationType::Integrated => engine == DatabaseType::SqlServer,
        // Redis: Azure Cache for Redis and Azure Managed Redis accept Entra
        // access tokens (they are Redis-typed profiles on Azure hosts).
        AuthenticationType::EntraBrowser | AuthenticationType::EntraDeviceCode => matches!(
            engine,
            DatabaseType::SqlServer
                | DatabaseType::AzureSqlDatabase
                | DatabaseType::Redis
                | DatabaseType::Kusto
                | DatabaseType::CosmosDb
                | DatabaseType::AnalysisServices
        ),
        // AWS IAM: RDS/Aurora (PostgreSQL, MySQL), ElastiCache / MemoryDB
        // (Redis) and DynamoDB. Google IAM: Cloud SQL only.
        AuthenticationType::AwsRdsIam { .. } => {
            engine == DatabaseType::DynamoDb
                || matches!(
                    engine.connection_kind(),
                    sqlly_lang::sqlmodel::ConnectionKind::PostgresWire
                        | sqlly_lang::sqlmodel::ConnectionKind::MySqlWire
                        | sqlly_lang::sqlmodel::ConnectionKind::Resp
                )
        }
        AuthenticationType::GcpCloudSqlIam { .. } => matches!(
            engine.connection_kind(),
            sqlly_lang::sqlmodel::ConnectionKind::PostgresWire
                | sqlly_lang::sqlmodel::ConnectionKind::MySqlWire
        ),
        // PostgreSQL 18's `oauth` method needs a validator module the server
        // operator installs, so it is offered for self-managed PostgreSQL.
        AuthenticationType::PostgresOAuth { .. } => engine == DatabaseType::Postgres,
    }
}

/// Preserve a custom port while replacing an untouched engine default.
pub fn port_after_engine_change(
    current_port: &str,
    previous: DatabaseType,
    next: DatabaseType,
) -> String {
    if current_port.trim().is_empty()
        || current_port.trim() == default_port(previous).to_string()
        || is_file_engine(previous)
        || is_file_engine(next)
    {
        let port = default_port(next);
        if port == 0 {
            String::new()
        } else {
            port.to_string()
        }
    } else {
        current_port.to_string()
    }
}

/// A Kusto link (`https://dataexplorer.azure.com/clusters/help/databases/Samples`,
/// or a cluster address with a query) turned into the cluster URI it points
/// at, with the database as its path (`https://help.kusto.windows.net/Samples`),
/// so the paste parser fills Cluster URI and Database. `None` for anything
/// else; the link's query is not part of a connection.
pub fn adx_web_url_to_cluster_uri(raw: &str) -> Option<String> {
    // Without its query, which may be damaged and is not needed here.
    let address = raw.split(['?', '#']).next()?;
    let link = sqlly_services::kusto_link::parse(address)?.ok()?;
    if address == raw && sqlly_core::KustoEndpoint::parse(raw).is_ok() {
        return None;
    }
    let mut uri = url::Url::parse(&link.cluster_uri).ok()?;
    // The path of an Azure Monitor address names a resource, so a database
    // cannot follow it.
    let monitor = sqlly_core::KustoEndpoint::parse(&link.cluster_uri)
        .is_ok_and(|endpoint| endpoint.monitor.is_some());
    if let Some(database) = link.database.as_ref().filter(|_| !monitor) {
        uri.path_segments_mut().ok()?.push(database);
    }
    Some(uri.as_str().trim_end_matches('/').to_string())
}

/// The name a new connection gets when Name is left blank, shown as the Name
/// field's placeholder: `Samples @ help` for a cluster, `app @ db.example.com`
/// for a server, the file name for SQLite / DuckDB. `None` until the server
/// (or file) is filled in.
pub fn suggested_connection_name(
    engine: DatabaseType,
    server: &str,
    database: &str,
) -> Option<String> {
    let server = server.trim();
    let database = database.trim();
    if server.is_empty() {
        return None;
    }
    if is_file_engine(engine) {
        let file = server.rsplit(['/', '\\']).next().unwrap_or(server);
        return (!file.is_empty()).then(|| file.to_string());
    }
    let host = if engine.is_dax() {
        crate::semantic_model::form::place(server)?
    } else if uses_cluster_uri(engine) {
        // `https://help.kusto.windows.net/Samples` → `help`.
        let after_scheme = server.split_once("://").map_or(server, |(_, h)| h);
        let host = after_scheme
            .split(['/', ':', ';'])
            .next()
            .unwrap_or_default();
        host.split('.').next().unwrap_or(host).to_string()
    } else {
        server.to_string()
    };
    if host.is_empty() {
        return None;
    }
    Some(if database.is_empty() {
        host
    } else {
        format!("{database} @ {host}")
    })
}

/// The engine a new connection form opens on: the active connection's,
/// else the engine of the most recently connected saved profile. `None`
/// keeps the form's own default.
pub fn starting_engine(
    active: Option<DatabaseType>,
    profiles: &[sqlly_core::ConnectionProfile],
) -> Option<DatabaseType> {
    active
        .or_else(|| {
            profiles
                .iter()
                .filter(|p| p.status.last_connected_at.is_some())
                .max_by_key(|p| p.status.last_connected_at)
                .map(|p| p.database_type)
        })
        .filter(|engine| connection_engine_supported(*engine))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::{SecretProvider, SecretRef};

    #[test]
    fn adx_web_links_become_cluster_uris_with_the_database() {
        assert_eq!(
            adx_web_url_to_cluster_uri(
                "https://dataexplorer.azure.com/clusters/help/databases/Samples"
            )
            .as_deref(),
            Some("https://help.kusto.windows.net/Samples")
        );
        assert_eq!(
            adx_web_url_to_cluster_uri(
                "https://dataexplorer.azure.com/clusters/mycluster.westeurope/databases/Logs?query=H4sI"
            )
            .as_deref(),
            Some("https://mycluster.westeurope.kusto.windows.net/Logs")
        );
        assert_eq!(
            adx_web_url_to_cluster_uri(
                "https://dataexplorer.azure.com/clusters/https%3A%2F%2Fmy.eastus.kusto.windows.net/databases/Db"
            )
            .as_deref(),
            Some("https://my.eastus.kusto.windows.net/Db")
        );
        assert_eq!(
            adx_web_url_to_cluster_uri("https://dataexplorer.azure.com/clusters/help").as_deref(),
            Some("https://help.kusto.windows.net")
        );
        assert_eq!(
            adx_web_url_to_cluster_uri("https://help.kusto.windows.net"),
            None
        );
        assert_eq!(
            adx_web_url_to_cluster_uri(
                "https://help.kusto.windows.net/Samples?web=0&query=StormEvents"
            )
            .as_deref(),
            Some("https://help.kusto.windows.net/Samples")
        );
        assert_eq!(
            adx_web_url_to_cluster_uri("https://dataexplorer.azure.com/"),
            None
        );
        // The result is something the paste parser fills both fields from.
        let parsed = sqlly_core::parse_connection_url(
            &adx_web_url_to_cluster_uri(
                "https://dataexplorer.azure.com/clusters/help/databases/Samples",
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(parsed.engine, DatabaseType::Kusto);
        assert_eq!(parsed.database.as_deref(), Some("Samples"));
    }

    #[test]
    fn the_suggested_name_follows_the_server_and_database() {
        assert_eq!(
            suggested_connection_name(
                DatabaseType::Kusto,
                "https://help.kusto.windows.net",
                "Samples"
            )
            .as_deref(),
            Some("Samples @ help")
        );
        assert_eq!(
            suggested_connection_name(DatabaseType::Kusto, "https://help.kusto.windows.net/", "")
                .as_deref(),
            Some("help")
        );
        assert_eq!(
            suggested_connection_name(DatabaseType::Postgres, "db.example.com", "app").as_deref(),
            Some("app @ db.example.com")
        );
        assert_eq!(
            suggested_connection_name(DatabaseType::Sqlite, "C:\\data\\shop.db", "").as_deref(),
            Some("shop.db")
        );
        assert_eq!(
            suggested_connection_name(DatabaseType::Kusto, "  ", "Samples"),
            None
        );
    }

    #[test]
    fn a_new_form_starts_on_the_active_or_most_recent_engine() {
        let mut older = sqlly_core::ConnectionProfile::sql_login(
            "pg",
            "localhost",
            "u",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: "k".into(),
            },
        );
        older.database_type = DatabaseType::Postgres;
        older.status.last_connected_at = Some(chrono::Utc::now() - chrono::Duration::hours(2));
        let mut newer = older.clone();
        newer.database_type = DatabaseType::Kusto;
        newer.status.last_connected_at = Some(chrono::Utc::now());
        let mut never = older.clone();
        never.database_type = DatabaseType::MySql;
        never.status.last_connected_at = None;
        let profiles = [older, never, newer];
        assert_eq!(starting_engine(None, &profiles), Some(DatabaseType::Kusto));
        assert_eq!(
            starting_engine(Some(DatabaseType::DuckDb), &profiles),
            Some(DatabaseType::DuckDb)
        );
        assert_eq!(starting_engine(None, &[]), None);
    }

    #[test]
    fn kusto_form_uses_a_cluster_uri_and_drops_sql_only_rows() {
        assert_eq!(
            server_placeholder(DatabaseType::Kusto),
            "https://mycluster.westeurope.kusto.windows.net"
        );
        assert_eq!(
            server_placeholder(DatabaseType::Postgres),
            "server.example.com"
        );
        assert_eq!(
            server_placeholder(DatabaseType::Sqlite),
            "/path/to/database.db"
        );
        assert!(!shows_transport_sections(DatabaseType::Kusto));
        assert!(shows_transport_sections(DatabaseType::SqlServer));
        assert!(!offers_all_databases(DatabaseType::Kusto));
        assert!(offers_all_databases(DatabaseType::SqlServer));
    }

    #[test]
    fn warehouses_get_their_own_address_rows() {
        for (engine, port, transports) in [
            (DatabaseType::Snowflake, 443, false),
            (DatabaseType::BigQuery, 443, false),
            (DatabaseType::Databricks, 443, false),
            (DatabaseType::Redshift, 5439, true),
        ] {
            assert!(is_warehouse(engine));
            assert_eq!(default_port(engine), port, "{engine:?}");
            assert_eq!(shows_transport_sections(engine), transports, "{engine:?}");
            assert_eq!(is_http_warehouse(engine), !transports, "{engine:?}");
            assert_eq!(uses_tls_modes(engine), transports, "{engine:?}");
            assert!(
                sqlly_core::warehouse::is_warehouse_host(engine, server_placeholder(engine)),
                "{engine:?}: the example must be an address the engine accepts"
            );
        }
        assert!(!is_warehouse(DatabaseType::Postgres));
        assert!(!is_warehouse(DatabaseType::Kusto));
    }

    #[test]
    fn warehouse_sign_ins_never_cross_engines() {
        assert!(authentication_supported(
            DatabaseType::Redshift,
            &sql_login()
        ));
        let token = AuthenticationType::AuthToken {
            secret_ref: SecretRef::empty_in_memory(),
        };
        for (engine, accepts_token) in [
            (DatabaseType::Snowflake, true),
            (DatabaseType::Databricks, true),
            (DatabaseType::BigQuery, false),
            (DatabaseType::Redshift, false),
        ] {
            assert_eq!(
                authentication_supported(engine, &token),
                accepts_token,
                "{engine:?}"
            );
            if engine != DatabaseType::Redshift {
                assert!(!authentication_supported(engine, &sql_login()));
            }
        }
        let google =
            AuthenticationType::Warehouse(sqlly_core::warehouse::WarehouseAuth::GoogleDefault {
                impersonate: None,
            });
        assert!(authentication_supported(DatabaseType::BigQuery, &google));
        assert!(!authentication_supported(DatabaseType::Snowflake, &google));
        assert!(!authentication_supported(DatabaseType::Postgres, &google));
    }

    #[test]
    fn bigquery_fills_in_its_only_host_and_takes_it_away_again() {
        assert_eq!(
            server_after_engine_change("db.example.com", DatabaseType::BigQuery),
            Some(BIGQUERY_HOST)
        );
        assert_eq!(
            server_after_engine_change(BIGQUERY_HOST, DatabaseType::BigQuery),
            None
        );
        assert_eq!(
            server_after_engine_change(BIGQUERY_HOST, DatabaseType::Postgres),
            Some("")
        );
        assert_eq!(
            server_after_engine_change("db.example.com", DatabaseType::Postgres),
            None
        );
    }

    #[test]
    fn a_held_back_engine_is_not_offered() {
        for engine in SELECTABLE_ENGINES {
            assert_eq!(
                labels().contains(&label_for(engine)),
                sqlly_core::release::is_engine_released(engine)
            );
        }
    }

    #[test]
    fn stores_with_one_host_fill_it_in_and_take_it_away_again() {
        for (engine, host) in [
            (DatabaseType::Firestore, "firestore.googleapis.com"),
            (DatabaseType::Pinecone, "api.pinecone.io"),
        ] {
            assert_eq!(server_after_engine_change("db", engine), Some(host));
            assert_eq!(server_after_engine_change(host, engine), None);
            assert_eq!(
                server_after_engine_change(host, DatabaseType::Postgres),
                Some("")
            );
        }
        assert_eq!(
            server_after_engine_change(BIGQUERY_HOST, DatabaseType::Pinecone),
            Some("api.pinecone.io")
        );
    }

    #[test]
    fn each_store_asks_for_the_sign_in_it_takes() {
        let fields = |engine| sign_in_fields(engine, "user", "password");
        let shown = |engine| {
            (
                fields(engine).user.is_some(),
                fields(engine).secret.is_some(),
            )
        };
        assert_eq!(shown(DatabaseType::DynamoDb), (true, true));
        assert_eq!(shown(DatabaseType::Firestore), (false, false));
        for engine in [
            DatabaseType::CosmosDb,
            DatabaseType::Qdrant,
            DatabaseType::Pinecone,
        ] {
            assert_eq!(shown(engine), (false, true), "{engine:?}");
        }
        for engine in [
            DatabaseType::MongoDb,
            DatabaseType::Cassandra,
            DatabaseType::Postgres,
        ] {
            assert_eq!(fields(engine).user, Some("user"), "{engine:?}");
            assert_eq!(fields(engine).secret, Some("password"), "{engine:?}");
        }
        for engine in DatabaseType::ALL {
            assert_eq!(store_note(engine).is_some(), engine.is_document_store());
            assert_eq!(
                authentication_supported(engine, &AuthenticationType::EntraBrowser),
                crate::connection_management::AuthMode::EntraBrowser.supported_for(engine),
                "{engine:?}"
            );
        }
        assert!(authentication_supported(
            DatabaseType::CosmosDb,
            &AuthenticationType::EntraBrowser
        ));
        assert!(!offers_azure_sql_servers(DatabaseType::CosmosDb));
        assert!(offers_azure_sql_servers(DatabaseType::SqlServer));
    }

    #[test]
    fn every_engine_label_resolves_back_to_its_engine() {
        let labels = labels();
        assert_eq!(labels.len(), selectable_engines().count());
        for (engine, label) in selectable_engines().zip(&labels) {
            assert_eq!(from_label(label), Some(engine));
        }
        assert_eq!(from_label("not an engine"), None);
    }

    /// Lance datasets and LanceDB databases are not servers, so their Notes
    /// placeholder has its own wording in both connection forms.
    #[test]
    fn lance_engines_get_their_own_notes_placeholder() {
        for management in [false, true] {
            let server = notes_placeholder_key(false, management);
            let lance = notes_placeholder_key(true, management);
            assert_ne!(server, lance);
            assert!(lance.ends_with("notes_placeholder_lance"), "{lance}");
            assert!(server.ends_with(".notes_placeholder"), "{server}");
        }
        assert!(DatabaseType::Lance.is_lance() && DatabaseType::LanceDb.is_lance());
        assert!(!DatabaseType::Postgres.is_lance());
    }

    #[test]
    fn local_lance_connections_require_a_native_target() {
        for engine in [DatabaseType::Lance, DatabaseType::LanceDb] {
            assert_eq!(
                connection_engine_supported(engine),
                cfg!(not(target_arch = "wasm32"))
            );
        }
    }

    #[test]
    fn auto_detect_heads_the_redis_compatible_group() {
        let labels = picker_labels();
        assert_eq!(labels.len(), selectable_engines().count() + 1);
        let at = labels
            .iter()
            .position(|l| *l == auto_detect_label())
            .unwrap();
        assert_eq!(labels[at + 1], label_for(DatabaseType::Valkey));
        assert_eq!(
            choice_from_label(&labels[at]),
            Some(EngineChoice::AutoDetect)
        );
        assert_eq!(
            choice_from_label(&label_for(DatabaseType::KeyDb)),
            Some(EngineChoice::Engine(DatabaseType::KeyDb))
        );
        assert!(
            labels
                .iter()
                .filter(|l| l.to_lowercase().contains("auto"))
                .any(|l| *l == auto_detect_label())
        );
    }

    #[test]
    fn auto_detect_follows_the_host_then_keeps_a_detected_flavor() {
        let elasticache = "clustercfg.a.b.use1.cache.amazonaws.com";
        assert_eq!(
            auto_detect_engine(elasticache, DatabaseType::Redis),
            DatabaseType::AmazonElastiCache
        );
        // Leaving the AWS host drops the managed service again.
        assert_eq!(
            auto_detect_engine("10.0.0.5", DatabaseType::AmazonElastiCache),
            DatabaseType::Redis
        );
        // A flavor an earlier connect detected survives editing.
        assert_eq!(
            auto_detect_engine("10.0.0.5", DatabaseType::Valkey),
            DatabaseType::Valkey
        );
        assert_eq!(
            picker_label(DatabaseType::Valkey, true),
            auto_detect_label()
        );
        assert_eq!(
            picker_label(DatabaseType::Postgres, true),
            label_for(DatabaseType::Postgres)
        );
    }

    #[test]
    fn auto_detect_onto_aws_lifts_disabled_tls_only() {
        use sqlly_core::TlsMode;
        let (redis, ec) = (DatabaseType::Redis, DatabaseType::AmazonElastiCache);
        assert_eq!(
            tls_after_auto_detect(TlsMode::Disable, redis, ec),
            TlsMode::Require
        );
        assert_eq!(
            tls_after_auto_detect(TlsMode::Disable, redis, DatabaseType::AmazonMemoryDb),
            TlsMode::Require
        );
        assert_eq!(
            tls_after_auto_detect(TlsMode::VerifyFull, redis, ec),
            TlsMode::VerifyFull
        );
        // Re-detecting the same service leaves a deliberate choice alone.
        assert_eq!(
            tls_after_auto_detect(TlsMode::Disable, ec, ec),
            TlsMode::Disable
        );
        assert_eq!(
            tls_after_auto_detect(TlsMode::Disable, ec, DatabaseType::Redis),
            TlsMode::Disable
        );
    }

    #[test]
    fn auto_detect_hint_names_tls_for_aws_services() {
        assert!(auto_detect_hint(DatabaseType::AmazonMemoryDb).contains("TLS"));
        assert!(!auto_detect_hint(DatabaseType::AmazonElastiCache).contains("TLS"));
        assert!(!auto_detect_hint(DatabaseType::Valkey).contains("TLS"));
        assert!(auto_detect_hint(DatabaseType::Redis).contains("connect"));
    }

    #[test]
    fn engine_search_is_case_insensitive_contains() {
        use gpui_component::searchable_list::SearchableListItem as _;
        let matching: Vec<_> = labels()
            .into_iter()
            .filter(|label| label.matches("memorydb"))
            .collect();
        assert_eq!(matching, vec![label_for(DatabaseType::AmazonMemoryDb)]);
        assert!(label_for(DatabaseType::Valkey).matches("VALK"));
    }

    #[test]
    fn a_rediss_url_pasted_over_tls_disable_ends_with_require() {
        use sqlly_core::TlsMode;
        let parsed =
            sqlly_core::parse_connection_url("rediss://app:pw@cache.example.com:6380/2").unwrap();
        assert_eq!(parsed.engine, DatabaseType::Redis);
        let (mode, encrypt, trust) = tls_after_paste((TlsMode::Disable, false, false), &parsed);
        assert_eq!(mode, TlsMode::Require);
        assert!(encrypt && trust, "the legacy flags follow the mode");
        // The valkeys spelling and a bare host behave the same.
        let parsed = sqlly_core::parse_connection_url("valkeys://cache.example.com").unwrap();
        assert_eq!(
            tls_after_paste((TlsMode::Disable, false, false), &parsed).0,
            TlsMode::Require
        );
    }

    #[test]
    fn a_rediss_paste_never_lowers_a_verifying_mode_and_redis_means_plaintext() {
        use sqlly_core::TlsMode;
        let tls = sqlly_core::parse_connection_url("rediss://cache.example.com").unwrap();
        for mode in [TlsMode::VerifyCa, TlsMode::VerifyFull] {
            let (encrypt, trust) = mode.legacy_flags();
            assert_eq!(
                tls_after_paste((mode, encrypt, trust), &tls),
                (mode, encrypt, trust),
                "{mode:?} kept"
            );
        }
        assert_eq!(
            tls_after_paste((TlsMode::Require, true, true), &tls).0,
            TlsMode::Require
        );
        // `redis://` is an explicit request for plaintext.
        let plain = sqlly_core::parse_connection_url("redis://cache.example.com").unwrap();
        assert_eq!(
            tls_after_paste((TlsMode::VerifyFull, true, false), &plain),
            (TlsMode::Disable, false, false)
        );
        // Other engines keep their explicit sslmode words.
        let pg = sqlly_core::parse_connection_url("postgres://h/db?sslmode=require").unwrap();
        assert_eq!(
            tls_after_paste((TlsMode::VerifyFull, true, false), &pg).0,
            TlsMode::Require
        );
    }

    fn sql_login() -> AuthenticationType {
        AuthenticationType::SqlLogin {
            username: "user".into(),
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: "secret".into(),
            },
        }
    }

    #[test]
    fn derived_name_from_parsed_url() {
        let parsed = sqlly_core::ParsedConnectionUrl {
            server: "localhost".into(),
            database: Some("appdb".into()),
            ..Default::default()
        };
        assert_eq!(derived_connection_name(&parsed), "appdb @ localhost");
    }

    #[test]
    fn selectable_engines_are_exactly_the_native_driver_set() {
        assert!(
            SELECTABLE_ENGINES
                .iter()
                .all(|engine| engine.has_native_driver())
        );
        assert_eq!(from_label("PostgreSQL"), Some(DatabaseType::Postgres));
        assert_eq!(from_label("Oracle Database"), Some(DatabaseType::Oracle));
        assert_eq!(from_label("IBM Db2"), None);
        assert_eq!(
            SELECTABLE_ENGINES.len(),
            DatabaseType::ALL
                .iter()
                .filter(|engine| engine.has_native_driver())
                .count()
        );
        let mut labels_seen = std::collections::BTreeSet::new();
        for engine in SELECTABLE_ENGINES {
            let found = sqlly_core::release::is_engine_released(engine).then_some(engine);
            assert_eq!(from_label(&label_for(engine)), found);
            assert_eq!(from_label(engine.display_name()), found);
            assert!(labels_seen.insert(label_for(engine)));
        }
    }

    #[test]
    fn default_ports_follow_documented_engine_ports() {
        assert_eq!(default_port(DatabaseType::CockroachDb), 26257);
        assert_eq!(default_port(DatabaseType::YugabyteDb), 5433);
        assert_eq!(default_port(DatabaseType::TiDb), 4000);
        assert_eq!(default_port(DatabaseType::Neon), 5432);
        assert_eq!(default_port(DatabaseType::WarehousePg), 5432);
        assert_eq!(default_port(DatabaseType::PlanetScale), 3306);
        assert_eq!(
            port_after_engine_change("5432", DatabaseType::Postgres, DatabaseType::CockroachDb),
            "26257"
        );
    }

    #[test]
    fn encrypt_after_engine_change_for_tls_required_engines() {
        assert!(encrypt_after_engine_change(false, DatabaseType::Neon));
        assert!(encrypt_after_engine_change(true, DatabaseType::Postgres));
        assert!(!encrypt_after_engine_change(false, DatabaseType::Postgres));
    }

    #[test]
    fn ports_follow_engine_defaults_without_overwriting_custom_values() {
        assert_eq!(
            port_after_engine_change("1433", DatabaseType::SqlServer, DatabaseType::Postgres),
            "5432"
        );
        assert_eq!(
            port_after_engine_change("15433", DatabaseType::SqlServer, DatabaseType::Postgres),
            "15433"
        );
        assert_eq!(
            port_after_engine_change("", DatabaseType::Sqlite, DatabaseType::MySql),
            "3306"
        );
    }

    #[test]
    fn duckdb_is_a_selectable_file_engine() {
        assert!(is_file_engine(DatabaseType::DuckDb));
        assert_eq!(default_port(DatabaseType::DuckDb), 0);
        assert!(labels().contains(&"DuckDB".to_string()));
        assert_eq!(from_label("DuckDB"), Some(DatabaseType::DuckDb));
        assert_eq!(
            port_after_engine_change("5432", DatabaseType::Postgres, DatabaseType::DuckDb),
            ""
        );
        assert!(file_engine_credentials_note(DatabaseType::DuckDb).contains(":memory:"));
        assert!(file_engine_credentials_note(DatabaseType::Sqlite).starts_with("SQLite"));
    }

    #[test]
    fn user_name_is_optional_only_where_the_server_accepts_none() {
        assert!(user_name_optional(DatabaseType::Sqlite));
        assert!(user_name_optional(DatabaseType::Redis));
        assert!(user_name_optional(DatabaseType::Valkey));
        assert!(user_name_optional(DatabaseType::AmazonMemoryDb));
        assert!(user_name_optional(DatabaseType::ClickHouse));
        assert!(!user_name_optional(DatabaseType::SqlServer));
        assert!(!user_name_optional(DatabaseType::Postgres));
        assert!(!user_name_optional(DatabaseType::MySql));
        assert_eq!(sql_login_user_placeholder(DatabaseType::SqlServer), "sa");
        assert_ne!(sql_login_user_placeholder(DatabaseType::Redis), "sa");
        assert_ne!(sql_login_user_placeholder(DatabaseType::ClickHouse), "sa");
    }

    #[test]
    fn clickhouse_is_a_selectable_network_engine_on_8123() {
        assert!(!is_file_engine(DatabaseType::ClickHouse));
        assert_eq!(default_port(DatabaseType::ClickHouse), 8123);
        assert!(labels().contains(&"ClickHouse".to_string()));
        assert_eq!(from_label("ClickHouse"), Some(DatabaseType::ClickHouse));
        assert_eq!(
            port_after_engine_change("5432", DatabaseType::Postgres, DatabaseType::ClickHouse),
            "8123"
        );
        assert!(uses_tls_modes(DatabaseType::ClickHouse));
        assert!(authentication_supported(
            DatabaseType::ClickHouse,
            &sql_login()
        ));
        assert!(!authentication_supported(
            DatabaseType::ClickHouse,
            &AuthenticationType::Integrated
        ));
    }

    #[test]
    fn oracle_is_a_selectable_network_engine_on_1521() {
        assert!(!is_file_engine(DatabaseType::Oracle));
        assert_eq!(default_port(DatabaseType::Oracle), 1521);
        assert!(labels().contains(&"Oracle Database".to_string()));
        assert_eq!(
            port_after_engine_change("5432", DatabaseType::Postgres, DatabaseType::Oracle),
            "1521"
        );
        assert!(!uses_tls_modes(DatabaseType::Oracle));
        assert!(database_placeholder(DatabaseType::Oracle).contains("SID:"));
        assert_eq!(database_placeholder(DatabaseType::Postgres), "(optional)");
        assert!(authentication_supported(DatabaseType::Oracle, &sql_login()));
        assert!(!authentication_supported(
            DatabaseType::Oracle,
            &AuthenticationType::Integrated
        ));
    }

    #[test]
    fn libsql_is_a_selectable_token_engine_on_8080() {
        assert!(!is_file_engine(DatabaseType::LibSql));
        assert!(uses_auth_token(DatabaseType::LibSql));
        assert!(!uses_auth_token(DatabaseType::Sqlite));
        assert!(!uses_auth_token(DatabaseType::ClickHouse));
        assert_eq!(default_port(DatabaseType::LibSql), 8080);
        assert!(labels().contains(&"libSQL / Turso".to_string()));
        assert_eq!(from_label("libSQL / Turso"), Some(DatabaseType::LibSql));
        assert_eq!(
            port_after_engine_change("5432", DatabaseType::Postgres, DatabaseType::LibSql),
            "8080"
        );
        assert!(uses_tls_modes(DatabaseType::LibSql));
        let token = AuthenticationType::AuthToken {
            secret_ref: SecretRef {
                provider: SecretProvider::InMemory,
                key: "tok".into(),
            },
        };
        assert!(authentication_supported(DatabaseType::LibSql, &token));
        assert!(!authentication_supported(
            DatabaseType::LibSql,
            &sql_login()
        ));
        assert!(!authentication_supported(DatabaseType::Postgres, &token));
        assert!(!authentication_supported(
            DatabaseType::LibSql,
            &AuthenticationType::Integrated
        ));
    }

    #[test]
    fn redis_family_is_selectable_on_6379_with_tls_modes_and_a_delimiter() {
        for engine in [
            DatabaseType::Redis,
            DatabaseType::Valkey,
            DatabaseType::KeyDb,
            DatabaseType::DragonflyDb,
            DatabaseType::AmazonElastiCache,
            DatabaseType::AmazonMemoryDb,
        ] {
            assert!(!is_file_engine(engine), "{engine:?}");
            assert_eq!(default_port(engine), 6379);
            assert!(uses_tls_modes(engine));
            assert!(uses_key_delimiter(engine));
            assert!(authentication_supported(engine, &sql_login()));
            assert!(!authentication_supported(
                engine,
                &AuthenticationType::Integrated
            ));
            assert_eq!(from_label(&label_for(engine)), Some(engine));
        }
        assert_eq!(from_label("Redis"), Some(DatabaseType::Redis));
        assert_eq!(label_for(DatabaseType::Valkey), "Redis-compatible · Valkey");
        assert_eq!(
            port_after_engine_change("5432", DatabaseType::Postgres, DatabaseType::Redis),
            "6379"
        );
        assert!(!uses_key_delimiter(DatabaseType::Postgres));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn lance_engines_join_the_native_roster_with_local_directory_defaults() {
        for (engine, label) in [
            (DatabaseType::Lance, "Lance dataset directory"),
            (DatabaseType::LanceDb, "LanceDB database directory"),
        ] {
            assert!(is_file_engine(engine));
            assert_eq!(default_port(engine), 0);
            assert_eq!(lance_directory_label(engine).as_deref(), Some(label));
            assert_eq!(
                port_after_engine_change("15433", DatabaseType::Postgres, engine),
                ""
            );
            assert!(user_name_optional(engine));
            assert!(!authentication_supported(engine, &sql_login()));
            assert!(SELECTABLE_ENGINES.contains(&engine));
            assert_eq!(from_label(engine.display_name()), Some(engine));
        }
        assert!(lance_read_only_note().contains("read-only"));
        assert_eq!(lance_directory_label(DatabaseType::Sqlite), None);
    }

    #[test]
    fn authentication_matrix_matches_driver_capabilities() {
        assert!(authentication_supported(
            DatabaseType::Postgres,
            &sql_login()
        ));
        assert!(!authentication_supported(
            DatabaseType::Sqlite,
            &sql_login()
        ));
        assert!(authentication_supported(
            DatabaseType::SqlServer,
            &AuthenticationType::Integrated
        ));
        assert!(!authentication_supported(
            DatabaseType::MySql,
            &AuthenticationType::Integrated
        ));
        assert!(authentication_supported(
            DatabaseType::AzureSqlDatabase,
            &AuthenticationType::EntraBrowser
        ));
        // Azure Redis signs in with Entra; the other Redis-protocol services
        // (Valkey, ElastiCache, MemoryDB, …) do not.
        assert!(authentication_supported(
            DatabaseType::Redis,
            &AuthenticationType::EntraBrowser
        ));
        assert!(authentication_supported(
            DatabaseType::Redis,
            &AuthenticationType::EntraDeviceCode
        ));
        assert!(!authentication_supported(
            DatabaseType::AmazonElastiCache,
            &AuthenticationType::EntraBrowser
        ));
        assert!(!authentication_supported(
            DatabaseType::Valkey,
            &AuthenticationType::EntraBrowser
        ));
        assert!(authentication_supported(
            DatabaseType::Postgres,
            &AuthenticationType::AwsRdsIam {
                username: "jane".into(),
                region: "us-west-2".into(),
                profile: None,
            }
        ));
        assert!(!authentication_supported(
            DatabaseType::SqlServer,
            &AuthenticationType::GcpCloudSqlIam {
                username: "alice".into(),
            }
        ));
        // ElastiCache / MemoryDB IAM: AWS IAM on every Redis-protocol label;
        // Google IAM never (Cloud SQL only).
        let aws_iam = AuthenticationType::AwsRdsIam {
            username: "iam-user".into(),
            region: "us-east-1".into(),
            profile: None,
        };
        assert!(authentication_supported(DatabaseType::Redis, &aws_iam));
        assert!(authentication_supported(
            DatabaseType::AmazonElastiCache,
            &aws_iam
        ));
        assert!(authentication_supported(
            DatabaseType::AmazonMemoryDb,
            &aws_iam
        ));
        assert!(!authentication_supported(
            DatabaseType::Redis,
            &AuthenticationType::GcpCloudSqlIam {
                username: "alice".into(),
            }
        ));
    }
    #[test]
    fn cluster_uri_engines_get_their_own_field_placeholders() {
        assert_eq!(
            secret_placeholder_key(DatabaseType::Kusto, "x.password"),
            "connections.editor.kusto_token_placeholder"
        );
        assert_eq!(
            secret_placeholder_key(DatabaseType::Postgres, "x.password"),
            "x.password"
        );
        assert_eq!(
            paste_placeholder(DatabaseType::Kusto),
            KUSTO_PASTE_PLACEHOLDER
        );
        assert_eq!(
            paste_placeholder(DatabaseType::SqlServer),
            GENERIC_PASTE_PLACEHOLDER
        );
    }
}
