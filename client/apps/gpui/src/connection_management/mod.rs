use std::{
    collections::{BTreeMap, HashSet},
    path::{Path, PathBuf},
};

use gpui::{
    AnyElement, Context, Entity, EventEmitter, ExternalPaths, Hsla, IntoElement, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Render, ScrollHandle, Styled,
    Subscription, Window, anchored, deferred, div, img, prelude::*, px, relative,
};
use sqlly_core::{
    AuthenticationType, AzureSqlDiscovery, ConnectionEnvironment, ConnectionManagementTree,
    ConnectionOptionsForm, ConnectionOptionsFormMode, ConnectionProfile, ConnectionTestStatus,
    DatabaseType, EntraAccountBinding, RegisteredServer, RegisteredServerStore, SecretProvider,
    SecretRef, TlsMode,
};
use sqlly_services::security::azure::{EntraAccountProfile, EntraTokenCacheRef};
use uuid::Uuid;

use crate::azure_registry::EntraAccountRegistryStore;
use crate::connection::{
    ClientEntity, ConnectionStore, EnvironmentEntity, GroupRefusal, ProjectEntity, SafetyFeatures,
    SqlAuthAccount,
};
use crate::dialog::{Dialog, DialogFrame};
use crate::entity_management::{EntityKind, SafetyField};
use crate::host_validator::{HostValidationResult, validate_host};
use crate::scrollbars::DraggableScrollbar;
use crate::theme::Theme;
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::color_picker::{ColorPicker, ColorPickerEvent, ColorPickerState};
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};

mod accounts;
mod actions;
mod azure;
mod cloud_iam_form;
mod entities;
mod form;
mod init;
pub(crate) mod lance_cloud_form;
pub(crate) mod lance_cloud_model;
#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod lance_cloud_summary;
mod tree;
mod widgets;

gpui::actions!(connection_management, [CloseConnectionManagement]);

/// Key context on the Connections & Settings dialog card. Escape is bound to
/// [`CloseConnectionManagement`] inside it (see
/// `crate::app::escape_key_bindings`).
pub const CONNECTION_MANAGEMENT_KEY_CONTEXT: &str = "ConnectionManagement";

/// Which TLS path row a Browse… button fills.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
pub(crate) enum TlsPathField {
    Ca,
    ClientCert,
    ClientKey,
}

use accounts::*;
pub(crate) use entities::is_supported_icon_path;
#[cfg(test)]
#[cfg(test)]
use tree::*;
use widgets::FooterAction;
#[cfg(test)]
use widgets::*;

/// Opening size of the dialog, in design units (the frame scales them). The
/// same numbers size the popped-out window so detaching does not reflow the
/// form.
pub(super) const DIALOG_WIDTH: f32 = 1170.0;
pub(super) const DIALOG_HEIGHT: f32 = 580.0;

const BASE_DISCLOSURE_ICON_SIZE: f32 = 10.0;
const DISCLOSURE_ICON_SCALE: f32 = 1.25;
const DISCLOSURE_ICON_SIZE: f32 = BASE_DISCLOSURE_ICON_SIZE * DISCLOSURE_ICON_SCALE;
const TREE_LEVEL_INDENT: f32 = 7.0;
/// Sentinel item in the client / project selects that clears the assignment.
fn none_choice() -> String {
    crate::localization::text("connections.management.no_entity_choice")
}

/// Top-level section of the connection workspace, mirroring the five tabs of
/// Swift's `ConnectionWorkspaceController` (Connections | Accounts | Clients |
/// Projects | Environments), rendered as a System Settings-style sidebar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkspacePane {
    Connections,
    Accounts,
    Clients,
    Projects,
    Environments,
}

impl WorkspacePane {
    pub const ALL: [WorkspacePane; 5] = [
        WorkspacePane::Connections,
        WorkspacePane::Accounts,
        WorkspacePane::Clients,
        WorkspacePane::Projects,
        WorkspacePane::Environments,
    ];

    fn label(self) -> String {
        crate::localization::text(match self {
            WorkspacePane::Connections => "connections.management.connections_pane",
            WorkspacePane::Accounts => "connections.management.accounts_pane",
            WorkspacePane::Clients => "connections.management.clients_pane",
            WorkspacePane::Projects => "connections.management.projects_pane",
            WorkspacePane::Environments => "connections.management.environments_pane",
        })
    }

    /// Glyph shown inside the sidebar item's colored icon square. Restricted
    /// to widely-covered BMP geometric shapes so every platform font renders
    /// them.
    fn glyph(self) -> &'static str {
        match self {
            WorkspacePane::Connections => "\u{2261}", // ≡
            WorkspacePane::Accounts => "@",
            WorkspacePane::Clients => "\u{25C6}",      // ◆
            WorkspacePane::Projects => "\u{25A3}",     // ▣
            WorkspacePane::Environments => "\u{25CF}", // ●
        }
    }

    /// Tint of the sidebar item's icon square (System Settings-style colored
    /// icons), sourced from theme colors so it adapts to light/dark.
    fn tint(self) -> Hsla {
        match self {
            WorkspacePane::Connections => Theme::accent(),
            WorkspacePane::Accounts => Theme::kind_database(),
            WorkspacePane::Clients => Theme::kind_table(),
            WorkspacePane::Projects => Theme::kind_procedure(),
            WorkspacePane::Environments => Theme::success(),
        }
    }

    /// The entity collection this pane edits, when it is an entity pane.
    fn entity_kind(self) -> Option<EntityKind> {
        match self {
            WorkspacePane::Clients => Some(EntityKind::Client),
            WorkspacePane::Projects => Some(EntityKind::Project),
            WorkspacePane::Environments => Some(EntityKind::Environment),
            _ => None,
        }
    }
}

/// Authentication mode selectable in new/edit connection forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthMode {
    SqlLogin,
    Integrated,
    EntraBrowser,
    AwsRdsIam,
    GcpCloudSqlIam,
    /// libSQL / Turso bearer token (blank for an anonymous local server).
    AuthToken,
    /// PostgreSQL 18 OAuth: browser (device-code) sign-in with an OpenID
    /// Connect provider.
    PgOAuth,
    /// PostgreSQL 18 OAuth with a bearer token the user pastes.
    PgOAuthToken,
    /// Snowflake, BigQuery, Databricks and Redshift: every sign-in they have
    /// is chosen inside [`crate::connection_editor_warehouse`].
    Warehouse,
    /// Azure Data Explorer with the Azure CLI, a managed identity or a service
    /// principal, chosen inside [`crate::connection_editor_kusto`].
    AzureIdentity,
}

impl AuthMode {
    pub const ALL: [AuthMode; 10] = [
        AuthMode::SqlLogin,
        AuthMode::Integrated,
        AuthMode::EntraBrowser,
        AuthMode::AwsRdsIam,
        AuthMode::GcpCloudSqlIam,
        AuthMode::AuthToken,
        AuthMode::PgOAuth,
        AuthMode::PgOAuthToken,
        AuthMode::Warehouse,
        AuthMode::AzureIdentity,
    ];

    pub fn label(self) -> String {
        crate::localization::text(match self {
            AuthMode::SqlLogin => "connections.auth.sql_login",
            AuthMode::Integrated => "connections.auth.windows",
            AuthMode::EntraBrowser => "connections.auth.microsoft_entra",
            AuthMode::AwsRdsIam => "connections.auth.aws_iam",
            AuthMode::GcpCloudSqlIam => "connections.auth.google_iam",
            AuthMode::AuthToken => "connections.auth.token",
            AuthMode::PgOAuth => "connections.auth.pg_oauth",
            AuthMode::PgOAuthToken => "connections.auth.pg_oauth_token",
            AuthMode::Warehouse => "connections.auth.warehouse",
            AuthMode::AzureIdentity => "connections.auth.azure_identity",
        })
    }

    /// [`Self::label`], in the words `engine` uses for it: a store that takes a
    /// key, or this computer's own Google sign-in, offers no "SQL Login".
    pub fn label_for(self, engine: DatabaseType) -> String {
        if self == AuthMode::SqlLogin && engine.is_dax() {
            return crate::localization::text("semantic_model.form.user_and_password");
        }
        if self != AuthMode::SqlLogin || !engine.is_document_store() {
            return self.label();
        }
        crate::localization::text(match engine {
            DatabaseType::Firestore => "connections.auth.google_account",
            DatabaseType::MongoDb | DatabaseType::Cassandra => "connections.auth.password",
            _ => "connections.auth.key",
        })
    }

    /// The mode a freshly chosen engine starts in.
    pub fn default_for(engine: DatabaseType) -> AuthMode {
        // Azure Data Explorer signs in with an Entra account first; a pasted
        // token is the fallback.
        // So does a semantic model, until its address says otherwise.
        if engine.is_kql() || engine.is_dax() {
            AuthMode::EntraBrowser
        } else if crate::engine_form::is_warehouse(engine) {
            AuthMode::Warehouse
        } else if crate::engine_form::uses_auth_token(engine) {
            AuthMode::AuthToken
        } else {
            AuthMode::SqlLogin
        }
    }

    /// The sign-in a form holds after its engine changes from `old` to
    /// `engine`. Shared by the connection editor and the management form.
    ///
    /// A file engine has no sign-in choice. Moving within the Redis family
    /// (Auto-detect following the host) keeps a sign-in the new flavor
    /// still accepts, e.g. IAM. SQL Server and Azure SQL keep a sign-in the
    /// user chose there, but not one the new engine cannot use (a pasted
    /// token, Windows sign-in on Azure SQL) and not Kusto's Entra default,
    /// which the user never picked for a SQL login server. Every other
    /// engine starts on its own default.
    pub fn after_engine_change(self, old: DatabaseType, engine: DatabaseType) -> AuthMode {
        if crate::engine_form::is_file_engine(engine) {
            return AuthMode::SqlLogin;
        }
        if old.is_command_engine() && engine.is_command_engine() && self.supported_for(engine) {
            return self;
        }
        let sql_server_family = matches!(
            engine,
            DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
        );
        if sql_server_family && self.supported_for(engine) && !old.is_kql() && !old.is_dax() {
            return self;
        }
        AuthMode::default_for(engine)
    }

    pub fn supported_for(self, engine: DatabaseType) -> bool {
        match self {
            AuthMode::SqlLogin => {
                !crate::engine_form::is_file_engine(engine)
                    && !crate::engine_form::uses_auth_token(engine)
                    && !crate::engine_form::is_warehouse(engine)
            }
            AuthMode::Warehouse => crate::engine_form::is_warehouse(engine),
            // None of them can run in a browser tab.
            AuthMode::AzureIdentity => {
                cfg!(not(target_arch = "wasm32")) && engine == DatabaseType::Kusto
            }
            AuthMode::AuthToken => crate::engine_form::uses_auth_token(engine),
            // Self-managed PostgreSQL 18+ with an OAuth validator installed;
            // the browser build has no PostgreSQL OAuth sign-in.
            AuthMode::PgOAuth | AuthMode::PgOAuthToken => {
                cfg!(not(target_arch = "wasm32")) && engine == DatabaseType::Postgres
            }
            AuthMode::Integrated => engine == DatabaseType::SqlServer,
            // Redis: Azure Cache for Redis / Azure Managed Redis. Kusto:
            // Azure Data Explorer and Fabric KQL, per-cluster audience.
            AuthMode::EntraBrowser => matches!(
                engine,
                DatabaseType::SqlServer
                    | DatabaseType::AzureSqlDatabase
                    | DatabaseType::Redis
                    | DatabaseType::Kusto
                    | DatabaseType::AnalysisServices
                    | DatabaseType::CosmosDb
            ),
            AuthMode::AwsRdsIam => {
                matches!(
                    crate::capabilities::cloud_iam_auth(engine),
                    crate::capabilities::Capability::Available
                )
            }
            // Google IAM is Cloud SQL only; AWS IAM also covers ElastiCache /
            // MemoryDB (Redis protocol), so the two modes gate separately.
            AuthMode::GcpCloudSqlIam => {
                !matches!(
                    engine.connection_kind(),
                    sqlly_lang::sqlmodel::ConnectionKind::Resp
                        | sqlly_lang::sqlmodel::ConnectionKind::DocStore
                ) && matches!(
                    crate::capabilities::cloud_iam_auth(engine),
                    crate::capabilities::Capability::Available
                )
            }
        }
    }
}

/// An unsaved duplicate the management form is editing: where it came from
/// and the copy (with its re-minted secret references) it was built from.
pub(crate) struct PendingDuplicate {
    /// Id of the saved profile the copy was made from; the copy is inserted
    /// directly after it on save.
    pub(crate) source: Uuid,
    pub(crate) copy: sqlly_core::DuplicatedProfile,
}

pub enum ConnectionManagementEvent {
    /// A profile was saved (created or updated). Carries the saved profile.
    Saved(ConnectionProfile),
    /// The user asked to connect using this profile (it was also saved).
    ConnectRequested(ConnectionProfile),
    /// A saved profile was deleted.
    Deleted(Uuid),
    /// The user dismissed the management window.
    Cancelled,
    /// The dialog moved into its own OS window. The host should drop its
    /// inline overlay slot without treating this as a dismissal — the same
    /// entity keeps running, rendered by the detached window.
    PoppedOut,
    /// User clicked a discovered Azure database — link it as a saved
    /// connection and connect.
    LinkAzureDatabase(AzureSqlDiscovery),
    /// The Accounts pane's "Add Account…" button was clicked. The host runs
    /// the interactive Entra browser sign-in and threads the outcome back via
    /// [`ConnectionManagement::on_signin_success`] /
    /// [`ConnectionManagement::on_signin_error`].
    AddEntraAccountRequested,
    /// The Accounts pane removed an Entra account. The host deletes its token
    /// from the OS keychain.
    EntraAccountRemoved(EntraTokenCacheRef),
    RefreshAzureServersRequested,
    /// An entity (client / project / environment) was added, saved, or
    /// removed — the host should refresh the sidebar grouping display.
    EntitiesChanged,
    /// Saving a new connection hit the free tier's saved-connection limit;
    /// the host opens the unlock window.
    UnlockRequested,
    /// Open the interactive Discover Local Cloud Profiles review modal.
    DiscoverCloudProfilesRequested,
}

impl EventEmitter<ConnectionManagementEvent> for ConnectionManagement {}

/// A flat, owned snapshot of a tree node used for rendering. Decoupling the
/// render plan from the borrowed `ConnectionManagementTree` lets the recursive
/// walk run under an immutable borrow while individual rows are built under the
/// mutable borrow `cx.listener` needs.
#[derive(Clone)]
struct RowPlan {
    id: String,
    label: String,
    depth: usize,
    has_children: bool,
    badges: Vec<String>,
}

struct EntityPaneRow {
    id: Uuid,
    name: String,
    color_hex: Option<String>,
    image_path: Option<String>,
    safety: SafetyFeatures,
}

pub struct ConnectionManagement {
    /// Route-aware service resolution shared with the app (see
    /// `ServiceRouter`): the inline form carries a saved ViaRelay route
    /// forward, so its Test Connection / database probe must resolve through
    /// that route instead of the in-process (direct-dialing) services.
    router: crate::service_router::ServiceRouter,
    log: crate::log_console::DiagnosticLog,
    /// Active workspace section (System Settings-style sidebar selection).
    pane: WorkspacePane,
    /// True when the connection form has edits that have not been saved.
    dirty: bool,
    /// Set when a close was requested with unsaved edits: the footer turns
    /// into the Save / Discard / Keep-editing prompt until it is answered.
    close_confirm: bool,
    /// True once the dialog has been popped out into its own OS window, where
    /// the window boundary is the dialog boundary and closing means closing
    /// the window rather than clearing the host's overlay slot.
    windowed: bool,
    /// Live host validation for the Server field (Swift parity).
    host_validation: HostValidationResult,
    /// Entra account binding saved into the profile for Entra auth modes.
    entra_account: Option<EntraAccountBinding>,
    /// Registered Entra accounts (Accounts pane + auth binding picker).
    entra_registry: EntraAccountRegistryStore,
    /// Shared SQL-token minter, injected by the app. Lets Test Connection and
    /// the Databases dropdown re-mint an expired Entra token before dialing
    /// (they used to dial with whatever token was last stamped and fail with
    /// "token expired"). `None` in tests.
    entra_sql_token_provider: Option<crate::azure_sql_token::EntraSqlTokenProvider>,
    entra_accounts: Vec<EntraAccountProfile>,
    entra_selected: Option<usize>,
    entra_status: String,
    entra_in_flight: bool,
    sql_accounts: Vec<SqlAuthAccount>,
    sql_selected: Option<Uuid>,
    connection_sql_account: Option<Uuid>,
    sql_account_name: String,
    sql_account_username: String,
    sql_account_name_input: Entity<InputState>,
    sql_account_username_input: Entity<InputState>,
    sql_account_password: Entity<InputState>,
    sql_account_status: String,
    /// Lazy database dropdown on the Database field.
    database_dropdown_open: bool,
    database_list: Option<Vec<String>>,
    database_loading: bool,
    database_list_error: Option<String>,
    /// Entity pane editor state (Clients / Projects / Environments).
    entity_selected: Option<Uuid>,
    /// Goes up when the pane shows another entry, so a late file is dropped.
    entity_loads: u64,
    entity_name: String,
    entity_color: String,
    entity_image_path: String,
    entity_name_input: Entity<InputState>,
    entity_color_picker: Entity<ColorPickerState>,
    entity_safety: SafetyFeatures,
    entity_status: String,
    search: String,
    name: String,
    server: String,
    port: String,
    database_type: DatabaseType,
    /// The Redis-family "Auto-detect" picker entry is chosen.
    engine_auto_detect: bool,
    database: String,
    username: String,
    aws_region: String,
    aws_profile: String,
    /// PostgreSQL OAuth settings; the role is `username`, the client secret
    /// or bearer token is the password field.
    pg_oauth_issuer: String,
    pg_oauth_client_id: String,
    pg_oauth_scope: String,
    #[cfg(not(target_arch = "wasm32"))]
    gcp_adc_status: String,
    password: Entity<InputState>,
    client: String,
    project: String,
    timeout: String,
    statement_timeout: String,
    startup_sql: String,
    /// Free-form notes kept on the connection (blank = none).
    notes: String,
    search_input: Entity<InputState>,
    name_input: Entity<InputState>,
    server_input: Entity<InputState>,
    port_input: Entity<InputState>,
    engine_select: Entity<SelectState<SearchableVec<crate::committed_select::CommittedItem>>>,
    /// What the engine trigger shows: the confirmed engine, not the row under
    /// the cursor while the list is open.
    engine_committed: crate::committed_select::Committed,
    database_input: Entity<InputState>,
    username_input: Entity<InputState>,
    aws_region_input: Entity<InputState>,
    pg_oauth_issuer_input: Entity<InputState>,
    pg_oauth_client_id_input: Entity<InputState>,
    pg_oauth_scope_input: Entity<InputState>,
    #[cfg(not(target_arch = "wasm32"))]
    aws_profile_select: Entity<SelectState<Vec<String>>>,
    #[cfg(not(target_arch = "wasm32"))]
    aws_profile_options: Vec<String>,
    #[cfg(not(target_arch = "wasm32"))]
    aws_profiles_loaded: bool,
    #[cfg(not(target_arch = "wasm32"))]
    aws_profile_select_stale: bool,
    timeout_input: Entity<InputState>,
    statement_timeout_input: Entity<InputState>,
    startup_sql_input: Entity<TextareaState>,
    notes_input: Entity<TextareaState>,
    /// Whether the Notes placeholder currently uses the Lance wording;
    /// shared with the placeholder's language-change closure.
    notes_placeholder_lance: std::rc::Rc<std::cell::Cell<bool>>,
    /// The engine the server field's placeholder was last set for (a Lance
    /// folder hint instead of a host name).
    server_placeholder_engine: std::cell::Cell<Option<DatabaseType>>,
    url_paste_input: Entity<InputState>,
    url_paste_open: bool,
    client_select: Entity<SelectState<Vec<String>>>,
    project_select: Entity<SelectState<Vec<String>>>,
    /// Sign-in section for Lance locations in object stores or managed
    /// LanceDB (shown only for those locations).
    lance_cloud: Entity<lance_cloud_form::LanceCloudForm>,
    /// Settings and sign-in for the cloud warehouses (empty for every other
    /// engine).
    warehouse_form: Entity<crate::connection_editor_warehouse::WarehouseForm>,
    /// Azure identity sign-ins, the proxy and the cluster note for Azure Data
    /// Explorer (empty for every other engine).
    kusto_form: Entity<crate::connection_editor_kusto::KustoForm>,
    oracle_form: Entity<crate::connection_editor_oracle::OracleForm>,
    _subscriptions: Vec<Subscription>,
    environment: ConnectionEnvironment,
    auth_mode: AuthMode,
    encrypt: bool,
    trust: bool,
    /// TLS verification mode for PostgreSQL/MySQL engines. Always a resolved
    /// mode (never `Legacy`); `encrypt`/`trust` are kept in sync so older
    /// readers of a saved profile behave the same.
    tls_mode: TlsMode,
    /// Direct or strict TLS as a pasted connection string asked for it, and the
    /// kind of engine it was for. `None` keeps the saved connection's setting.
    pasted_tls_direct: Option<(sqlly_core::ConnectionKind, bool)>,
    tls_ca_file: String,
    tls_client_cert_file: String,
    tls_client_key_file: String,
    tls_ca_input: Entity<InputState>,
    tls_cert_input: Entity<InputState>,
    tls_key_input: Entity<InputState>,
    tls_mode_select: Entity<SelectState<Vec<String>>>,
    block_select: bool,
    approved_changes: bool,
    rollback: bool,
    editing_id: Option<Uuid>,
    /// The connection's edit count when the form was filled.
    editing_edit: u64,
    /// Goes up when the form shows another connection, so a late file is
    /// dropped. Saving a new connection gives it an id and keeps the count.
    form_loads: u64,
    /// The client and project the form was filled with.
    opened_groups: (String, String),
    /// Set while the form holds an unsaved copy of a saved connection (the
    /// list footer's duplicate button). Save inserts the copy beside its
    /// source and copies the source's keyring secrets into the copy's own
    /// entries; anything else that resets the form drops it unwritten.
    /// Never set together with `editing_id`.
    duplicate_of: Option<PendingDuplicate>,
    expanded: HashSet<String>,
    selected: Option<String>,
    tree: ConnectionManagementTree,
    azure_discoveries: Vec<AzureSqlDiscovery>,
    azure_servers_loading: bool,
    azure_servers_error: Option<String>,
    azure_server_dropdown_open: bool,
    /// True once the "ask my admin for the Reader role" message has been copied
    /// to the clipboard from the info affordance, so the UI can confirm it.
    azure_server_help_copied: bool,
    testing: bool,
    /// A Test All pass is running; the button disables so passes never
    /// overlap and connections are only ever dialed one at a time.
    testing_all: bool,
    test_result: Option<String>,
    test_success: bool,
    status_message: String,
    /// Unified dialog chrome geometry (position/size + in-flight drags).
    frame: DialogFrame,
    /// Width of the left pane (server list) in scaled pixels.
    split_left_width: f32,
    connection_tree_scroll: ScrollHandle,
    account_list_scroll: ScrollHandle,
    entity_list_scroll: ScrollHandle,
    /// True while the user is dragging the split divider.
    is_split_resizing: bool,
    split_resize_start_pos: Point<Pixels>,
    split_resize_start_width: f32,
    /// The dialog's own focus target. The dialog takes focus when it first
    /// renders (and on any click inside it) so keystrokes stop reaching the
    /// query editor behind it: Enter used to type a newline into the hidden
    /// tab and Ctrl+Z undo edits there.
    focus_handle: gpui::FocusHandle,
    focus_requested: bool,
}

impl gpui::Focusable for ConnectionManagement {
    fn focus_handle(&self, _: &gpui::App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for ConnectionManagement {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_notes_placeholder(window, cx);
        if !self.focus_requested {
            self.focus_requested = true;
            window.focus(&self.focus_handle, cx);
        }
        let title = crate::localization::text(if self.dirty {
            "connections.management.dialog_title_edited"
        } else {
            "connections.management.dialog_title"
        });

        let content: AnyElement = match self.pane {
            WorkspacePane::Connections => self.render_connections_pane(window, cx),
            WorkspacePane::Accounts => self.render_accounts_pane(cx),
            pane => {
                let kind = pane.entity_kind().expect("non-entity panes handled above");
                self.render_entity_pane(kind, cx)
            }
        };
        let nav = self.render_nav(cx);

        // ----- Dialog -----
        // The chrome owns the outer move/resize; the extra overlay listeners
        // keep the body-internal split-divider drag tracked across the whole
        // window, same as the old backdrop did.
        //
        // This is a data-entry surface holding half-typed servers, ports, and
        // credentials, so it deliberately does NOT quick-close: a click on the
        // scrim does nothing, and every close route — Escape included (see
        // `handle_close_action`) — runs through `request_close`, which prompts
        // when there are unsaved edits.
        let mut dialog = Dialog::new("cm-dialog", |this: &mut Self| &mut this.frame)
            .title(title)
            .track_focus(&self.focus_handle)
            .key_context(CONNECTION_MANAGEMENT_KEY_CONTEXT)
            .easy_close(false)
            .bare_body()
            .use_default_close(false)
            .dismiss_on_scrim_click(false)
            .windowed(self.windowed)
            .on_close(|this, window, cx| this.request_close(window, cx))
            .children_body(crate::browser_preview::preview_banner(
                &if crate::connection::connections_are_proxied() {
                    crate::localization::text("connections.management.proxy_browser_banner")
                } else {
                    crate::localization::text("connections.management.browser_preview_banner")
                },
            ))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(nav)
                    .child(content),
            );

        if !self.windowed {
            dialog = dialog.detachable(|this, _window, cx| this.pop_out(cx));
        }

        if self.close_confirm {
            dialog = Self::unsaved_prompt(dialog, cx);
        }

        dialog
            .build(self, window, cx)
            .on_key_down(cx.listener(Self::handle_key_down))
            // Escape arrives as an action (the scoped binding), on the
            // chrome's overlay, an ancestor of the focused card.
            .on_action(cx.listener(Self::handle_close_action))
            .on_mouse_move(cx.listener(Self::handle_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
            // Keeps a scrollbar drag tracking once the pointer leaves the
            // narrow track (the list/tree scrollbars in this dialog).
            .scrollbar_drag_area()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use sqlly_core::ConnectionManagementNodeKind;
    use uuid::Uuid;

    fn temp_store() -> ConnectionStore {
        let path = std::env::temp_dir().join(format!("sqlly-cm-test-{}.json", Uuid::new_v4()));
        ConnectionStore::from_path(path)
    }

    #[test]
    fn copy_duplicate_secrets_copies_readable_entries_and_counts_the_rest() {
        keyring::mock::install();
        let readable_from = Uuid::new_v4();
        let readable_to = Uuid::new_v4();
        let missing_from = Uuid::new_v4();
        let missing_to = Uuid::new_v4();
        crate::sql_credentials::store_password(readable_from, "hunter2").unwrap();
        let keychain = |id: Uuid| sqlly_core::SecretRef {
            provider: sqlly_core::SecretProvider::MacOsKeychain,
            key: id.to_string(),
        };
        let secrets = vec![
            sqlly_core::SecretCopy {
                from: keychain(readable_from),
                to: keychain(readable_to),
            },
            sqlly_core::SecretCopy {
                from: keychain(missing_from),
                to: keychain(missing_to),
            },
        ];

        let failures = actions::copy_duplicate_secrets(&secrets);

        assert_eq!(failures, 1, "only the entry with nothing stored fails");
        assert_eq!(
            crate::sql_credentials::load_password(readable_to)
                .unwrap()
                .as_deref(),
            Some("hunter2"),
            "the copy owns its own entry with the same value"
        );
        assert_eq!(
            crate::sql_credentials::load_password(readable_from)
                .unwrap()
                .as_deref(),
            Some("hunter2"),
            "the original's entry is untouched"
        );
        assert_eq!(
            crate::sql_credentials::load_password(missing_to).unwrap(),
            None
        );
    }

    #[test]
    fn secrets_not_copied_warning_reads_naturally() {
        assert_eq!(actions::secrets_not_copied_warning(0), None);
        let one = actions::secrets_not_copied_warning(1).unwrap();
        assert!(
            one.starts_with("one saved secret could not be read"),
            "{one}"
        );
        let many = actions::secrets_not_copied_warning(3).unwrap();
        assert!(
            many.starts_with("3 saved secrets could not be read"),
            "{many}"
        );
    }

    #[test]
    fn carry_unexposed_fields_keeps_everything_the_inline_form_has_no_control_for() {
        let mut source =
            ConnectionStore::create_sql_login("src", "db", 5432, None, "u", "", true, false);
        source.route = sqlly_core::connection::ConnectionRoute::ViaRelay {
            relay_device_id: "dev".into(),
            pair_id: "pair".into(),
            relay_hint: None,
        };
        source.confirm_data_changes = true;
        source.allow_unbounded_mutations = false;
        source.production_override = Some(true);
        source.rollback_policy_defaulted = true;
        source.provenance = sqlly_core::ConnectionProvenance::Imported;
        source.status.record_test_success(Utc::now());
        source.favorite = true;
        source.application_name = "custom-app".into();
        source.tunnel_profile = Some(Uuid::new_v4());
        source.transport = sqlly_core::TransportChain {
            proxy: Some(sqlly_core::ProxyHop {
                kind: sqlly_core::ProxyKind::Socks5,
                host: "proxy".into(),
                port: 1080,
                username: None,
                password: None,
            }),
            ssh: None,
            kube: None,
            ssm: None,
        };
        source.masking.include.push(sqlly_core::MaskRule {
            pattern: "ssn".into(),
            scope: sqlly_core::RuleScope::ColumnName,
        });
        source.tls_trust_os_roots = true;
        source.enforce_read_only = true;
        source.confirm_redis_flush_commands = false;
        source.redis_key_delimiter = Some("/".into());
        source.hide_schema("app", "staging");
        source.display_time_zone = Some(sqlly_core::DisplayTimeZone::Named("Asia/Tokyo".into()));

        // What the form rebuilt from its own fields: everything else default.
        let mut rebuilt = ConnectionStore::create_sql_login(
            "renamed",
            "db2",
            5433,
            Some("x".into()),
            "u2",
            "",
            false,
            true,
        );
        form::carry_unexposed_fields(&mut rebuilt, &source);

        // Form-owned fields are untouched…
        assert_eq!(rebuilt.name, "renamed");
        assert_eq!(rebuilt.server, "db2");
        assert_eq!(rebuilt.port, 5433);
        assert_ne!(rebuilt.id, source.id);
        // …and every unexposed one now matches the source.
        assert_eq!(rebuilt.route, source.route);
        assert_eq!(rebuilt.confirm_data_changes, source.confirm_data_changes);
        assert_eq!(
            rebuilt.allow_unbounded_mutations,
            source.allow_unbounded_mutations
        );
        assert_eq!(rebuilt.production_override, source.production_override);
        assert_eq!(
            rebuilt.rollback_policy_defaulted,
            source.rollback_policy_defaulted
        );
        assert_eq!(rebuilt.provenance, source.provenance);
        assert_eq!(rebuilt.status, source.status);
        assert_eq!(rebuilt.favorite, source.favorite);
        assert_eq!(rebuilt.application_name, source.application_name);
        assert_eq!(rebuilt.tunnel_profile, source.tunnel_profile);
        assert_eq!(rebuilt.transport, source.transport);
        assert_eq!(rebuilt.masking, source.masking);
        assert!(rebuilt.tls_trust_os_roots);
        assert!(rebuilt.enforce_read_only);
        assert!(!rebuilt.confirm_redis_flush_commands);
        assert_eq!(rebuilt.redis_key_delimiter, source.redis_key_delimiter);
        assert_eq!(rebuilt.hidden_schemas, source.hidden_schemas);
        assert_eq!(rebuilt.display_time_zone, source.display_time_zone);
    }

    #[test]
    fn build_tree_from_empty_store_has_root_only() {
        let store = temp_store();
        let tree = ConnectionManagement::build_tree_from(&store);
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.kind == ConnectionManagementNodeKind::SqlServersRoot)
        );
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|n| n.kind == ConnectionManagementNodeKind::SavedProfile)
                .count(),
            0
        );
    }

    #[test]
    fn pg_oauth_modes_are_offered_for_self_managed_postgres_only() {
        for mode in [AuthMode::PgOAuth, AuthMode::PgOAuthToken] {
            assert!(mode.supported_for(DatabaseType::Postgres), "{mode:?}");
            for engine in [
                DatabaseType::MySql,
                DatabaseType::SqlServer,
                DatabaseType::CockroachDb,
                DatabaseType::Neon,
                DatabaseType::Redis,
            ] {
                assert!(!mode.supported_for(engine), "{mode:?} {engine:?}");
            }
        }
    }

    #[test]
    fn new_connection_auth_modes_exclude_entra_device_code() {
        assert_eq!(
            AuthMode::ALL.map(AuthMode::label),
            [
                "SQL Login",
                "Windows",
                "Microsoft Entra",
                "AWS IAM",
                "Google IAM",
                "Auth token",
                "OAuth (PostgreSQL 18+)",
                "OAuth token",
                "Warehouse sign-in",
                "Azure identity"
            ]
        );
    }

    #[test]
    fn only_azure_data_explorer_offers_an_azure_identity() {
        for engine in DatabaseType::ALL {
            assert_eq!(
                AuthMode::AzureIdentity.supported_for(engine),
                engine == DatabaseType::Kusto,
                "{engine:?}"
            );
        }
        assert_eq!(
            AuthMode::AzureIdentity
                .after_engine_change(DatabaseType::Kusto, DatabaseType::SqlServer),
            AuthMode::default_for(DatabaseType::SqlServer)
        );
    }

    #[test]
    fn warehouses_offer_only_their_own_sign_in_section() {
        for engine in [
            DatabaseType::Snowflake,
            DatabaseType::BigQuery,
            DatabaseType::Databricks,
            DatabaseType::Redshift,
        ] {
            let offered: Vec<_> = AuthMode::ALL
                .into_iter()
                .filter(|mode| mode.supported_for(engine))
                .collect();
            assert_eq!(offered, [AuthMode::Warehouse], "{engine:?}");
            assert_eq!(AuthMode::default_for(engine), AuthMode::Warehouse);
        }
        assert!(!AuthMode::Warehouse.supported_for(DatabaseType::Postgres));
    }

    /// AWS IAM covers RDS/Aurora and ElastiCache / MemoryDB (Redis); Google
    /// IAM is Cloud SQL only, so it is not offered on Redis connections.
    #[test]
    fn aws_iam_is_offered_for_redis_but_google_iam_is_not() {
        assert!(AuthMode::AwsRdsIam.supported_for(DatabaseType::Redis));
        assert!(AuthMode::AwsRdsIam.supported_for(DatabaseType::AmazonElastiCache));
        assert!(AuthMode::AwsRdsIam.supported_for(DatabaseType::AmazonMemoryDb));
        assert!(AuthMode::AwsRdsIam.supported_for(DatabaseType::DynamoDb));
        assert!(!AuthMode::AwsRdsIam.supported_for(DatabaseType::MongoDb));
        assert!(!AuthMode::GcpCloudSqlIam.supported_for(DatabaseType::DynamoDb));
        assert!(!AuthMode::GcpCloudSqlIam.supported_for(DatabaseType::Redis));
        assert!(!AuthMode::GcpCloudSqlIam.supported_for(DatabaseType::AmazonMemoryDb));
        assert!(AuthMode::GcpCloudSqlIam.supported_for(DatabaseType::Postgres));
    }

    /// libSQL / Turso is the only engine that signs in with a token, and it
    /// starts in that mode; every other engine keeps SQL Login.
    #[test]
    fn auth_token_mode_is_libsql_only_and_its_default() {
        assert!(AuthMode::AuthToken.supported_for(DatabaseType::LibSql));
        assert!(!AuthMode::SqlLogin.supported_for(DatabaseType::LibSql));
        assert!(!AuthMode::Integrated.supported_for(DatabaseType::LibSql));
        assert!(!AuthMode::AwsRdsIam.supported_for(DatabaseType::LibSql));
        for engine in [
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::MySql,
            DatabaseType::ClickHouse,
            DatabaseType::Sqlite,
        ] {
            assert!(!AuthMode::AuthToken.supported_for(engine), "{engine:?}");
        }
        assert_eq!(
            AuthMode::default_for(DatabaseType::LibSql),
            AuthMode::AuthToken
        );
        assert_eq!(
            AuthMode::default_for(DatabaseType::Postgres),
            AuthMode::SqlLogin
        );
    }

    #[test]
    fn sole_entra_account_is_automatically_bindable() {
        let account = EntraAccountProfile::new(
            "alex@contoso.com",
            "tenant",
            "home",
            Some("Alex".to_string()),
            Utc::now(),
        );
        let binding = sole_entra_binding(std::slice::from_ref(&account)).unwrap();
        assert_eq!(binding.account_id, account.id.0);
        assert_eq!(binding.tenant_id, "tenant");
        assert_eq!(binding.username.as_deref(), Some("alex@contoso.com"));
        assert!(sole_entra_binding(&[]).is_none());
        assert!(sole_entra_binding(&[account.clone(), account]).is_none());
    }

    #[test]
    fn connection_tree_disclosure_icon_is_125_percent_of_the_original() {
        assert_eq!(DISCLOSURE_ICON_SCALE, 1.25);
        assert_eq!(DISCLOSURE_ICON_SIZE, 12.5);
    }

    #[test]
    fn connection_tree_level_indent_is_reduced_by_half() {
        assert_eq!(TREE_LEVEL_INDENT, 14.0 * 0.5);
    }

    #[test]
    fn connection_tree_content_width_grows_for_deeper_longer_rows() {
        let short = RowPlan {
            id: "short".to_string(),
            label: "SQL".to_string(),
            depth: 0,
            has_children: false,
            badges: Vec::new(),
        };
        let long = RowPlan {
            id: "long".to_string(),
            label: "a-very-long-server-name.database.windows.net".to_string(),
            depth: 4,
            has_children: false,
            badges: vec!["linked".to_string()],
        };
        assert!(connection_tree_content_width(&[long]) > connection_tree_content_width(&[short]));
    }

    #[test]
    fn saved_connection_health_is_badged_and_described() {
        let store = temp_store();
        let mut profile = ConnectionStore::create_sql_login(
            "primary",
            "localhost",
            1433,
            None,
            "sa",
            "secret",
            true,
            false,
        );
        let observed = Utc::now() - chrono::Duration::minutes(5);
        profile
            .status
            .record_failure(observed, "password=hunter2 refused");
        store.add(profile.clone());

        let tree = ConnectionManagement::build_tree_from(&store);
        let node = tree
            .nodes
            .iter()
            .find(|node| node.id.0 == format!("profile:{}", profile.id.0))
            .unwrap();
        assert!(node.badges.iter().any(|badge| badge == "failed"));
        let description =
            connection_health_description(&profile, observed + chrono::Duration::minutes(5));
        assert!(description.contains("failed · 5m ago"));
        assert!(description.contains("password=<redacted> refused"));
    }

    #[test]
    fn connection_health_age_is_bounded_for_clock_skew() {
        assert_eq!(
            relative_health_age(chrono::Duration::seconds(-5)),
            "just now"
        );
        assert_eq!(relative_health_age(chrono::Duration::hours(2)), "2h ago");
        assert_eq!(relative_health_age(chrono::Duration::days(3)), "3d ago");
    }

    #[test]
    fn locked_scrollbar_uses_a_dim_full_track_thumb() {
        assert_eq!(scrollbar_metrics(300.0, 0.0, 0.0), (false, 0.0, 1.0));
    }

    #[test]
    fn scrollable_scrollbar_thumb_tracks_offset() {
        let (scrollable, start, size) = scrollbar_metrics(100.0, 300.0, -150.0);
        assert!(scrollable);
        assert_eq!(size, 0.25);
        assert_eq!(start, 0.375);
    }

    #[test]
    fn entity_icon_picker_accepts_supported_extensions_case_insensitively() {
        for path in [
            "client.PNG",
            "project.jpg",
            "environment.JPEG",
            "icon.gif",
            "icon.svg",
            "icon.ico",
            "icon.bmp",
            "icon.webp",
        ] {
            assert!(is_supported_icon_path(Path::new(path)), "{path}");
        }
        assert!(!is_supported_icon_path(Path::new("icon.txt")));
        assert!(!is_supported_icon_path(Path::new("icon")));
    }

    #[test]
    fn build_tree_from_store_surfaces_saved_profiles() {
        let store = temp_store();
        let profile = ConnectionStore::create_sql_login(
            "MyConn",
            "localhost",
            1433,
            Some("app".to_string()),
            "sa",
            "pw",
            true,
            false,
        );
        store.add(profile);

        let tree = ConnectionManagement::build_tree_from(&store);
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|n| n.kind == ConnectionManagementNodeKind::SavedProfile)
                .count(),
            1
        );
        assert!(tree.nodes.iter().any(|n| n.label == "MyConn"));
        // The registered server id must match the profile id so a tree
        // selection resolves back to the right profile.
        let saved = tree
            .nodes
            .iter()
            .find(|n| n.kind == ConnectionManagementNodeKind::SavedProfile)
            .unwrap();
        assert!(saved.profile_id.is_some());
    }

    // Regression (KC-N1): clicking the `help` server row or the `Samples`
    // database row of a Kusto connection only expanded it and left the form
    // on "Add a new connection". A server/database row holding one connection
    // now resolves to that profile; a row holding several resolves to none.
    #[test]
    fn server_and_database_rows_resolve_to_their_sole_connection() {
        let store = temp_store();
        let mut kusto = ConnectionStore::create_sql_login(
            "help",
            "help.kusto.windows.net",
            443,
            Some("Samples".to_string()),
            "",
            "",
            true,
            false,
        );
        kusto.database_type = DatabaseType::Kusto;
        store.add(kusto.clone());
        store.add(ConnectionStore::create_sql_login(
            "a", "shared", 1433, None, "sa", "pw", true, false,
        ));
        store.add(ConnectionStore::create_sql_login(
            "a", "shared", 1433, None, "sa", "pw", true, false,
        ));

        let tree = ConnectionManagement::build_tree_from(&store);
        let row = |kind: ConnectionManagementNodeKind, label: &str| {
            tree.nodes
                .iter()
                .find(|n| n.kind == kind && n.label == label)
                .unwrap_or_else(|| panic!("{kind:?} {label}"))
                .id
                .0
                .clone()
        };
        let kusto_id = Some(kusto.id.0);
        let server = row(ConnectionManagementNodeKind::SqlServer, "help");
        let database = row(ConnectionManagementNodeKind::SqlDatabase, "Samples");
        let leaf = format!("profile:{}", kusto.id.0);
        assert_eq!(profile_for_node(&tree, &server), kusto_id);
        assert_eq!(profile_for_node(&tree, &database), kusto_id);
        assert_eq!(profile_for_node(&tree, &leaf), kusto_id);

        // Two connections share the "a" server row: it names neither.
        let shared = row(ConnectionManagementNodeKind::SqlServer, "a");
        assert_eq!(profile_for_node(&tree, &shared), None);
        // Grouping rows above the server never load a connection.
        let kusto_root = tree
            .nodes
            .iter()
            .find(|n| n.kind == ConnectionManagementNodeKind::KustoRoot)
            .expect("Kusto connections get their own section");
        assert_eq!(profile_for_node(&tree, &kusto_root.id.0), None);
    }

    #[test]
    fn build_tree_from_store_deduplicates_by_stable_profile_id() {
        // Two distinct profiles (distinct ids) produce two saved-profile nodes,
        // even if they share a display name.
        let store = temp_store();
        store.add(ConnectionStore::create_sql_login(
            "dup", "s1", 1433, None, "sa", "pw", true, false,
        ));
        store.add(ConnectionStore::create_sql_login(
            "dup", "s2", 1433, None, "sa", "pw", true, false,
        ));
        let tree = ConnectionManagement::build_tree_from(&store);
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|n| n.kind == ConnectionManagementNodeKind::SavedProfile)
                .count(),
            2
        );
    }

    #[test]
    fn via_relay_profile_gets_a_relay_badge() {
        use sqlly_core::connection::ConnectionRoute;
        let store = temp_store();
        let mut profile = ConnectionStore::create_sql_login(
            "Relayed",
            "db.internal",
            1433,
            None,
            "sa",
            "pw",
            true,
            false,
        );
        profile.route = ConnectionRoute::ViaRelay {
            relay_device_id: "dev-1".to_string(),
            pair_id: "pair-1".to_string(),
            relay_hint: None,
        };
        store.add(profile);

        let tree = ConnectionManagement::build_tree_from(&store);
        let node = tree
            .nodes
            .iter()
            .find(|n| n.kind == ConnectionManagementNodeKind::SavedProfile)
            .expect("saved profile node");
        assert!(
            node.badges.iter().any(|b| b == RELAY_BADGE),
            "expected a \"{RELAY_BADGE}\" badge, got {:?}",
            node.badges
        );
    }

    #[test]
    fn direct_profile_has_no_relay_badge() {
        let store = temp_store();
        store.add(ConnectionStore::create_sql_login(
            "DirectConn",
            "localhost",
            1433,
            None,
            "sa",
            "pw",
            true,
            false,
        ));
        let tree = ConnectionManagement::build_tree_from(&store);
        let node = tree
            .nodes
            .iter()
            .find(|n| n.kind == ConnectionManagementNodeKind::SavedProfile)
            .expect("saved profile node");
        assert!(!node.badges.iter().any(|b| b == RELAY_BADGE));
    }

    fn sample_azure_discovery(
        account: &str,
        sub: &str,
        server: &str,
        db: &str,
    ) -> AzureSqlDiscovery {
        AzureSqlDiscovery {
            account_id: account.to_string(),
            username: format!("user@{}", account),
            tenant_id: format!("tenant-{}", account),
            subscription_id: sub.to_string(),
            subscription_name: Some(format!("Sub {}", sub)),
            resource_group: format!("rg-{}", server),
            server_id: format!("/sub/{}/servers/{}", sub, server),
            server_name: server.to_string(),
            server_fqdn: format!("{}.database.windows.net", server),
            location: "eastus".to_string(),
            database_id: format!("/sub/{}/servers/{}/dbs/{}", sub, server, db),
            database_name: db.to_string(),
            service_tier: Some("GeneralPurpose".to_string()),
            status: Some("Online".to_string()),
            linked_profile_id: None,
            kind: Default::default(),
            arc_host: None,
        }
    }

    #[test]
    fn build_tree_with_azure_merges_saved_and_discovered() {
        let store = temp_store();
        store.add(ConnectionStore::create_sql_login(
            "MyConn",
            "localhost",
            1433,
            None,
            "sa",
            "pw",
            true,
            false,
        ));
        let _ = ConnectionManagement::build_tree_from(&store); // just exercise it
        let discoveries = vec![sample_azure_discovery("acct", "sub", "srv", "db")];
        let tree = ConnectionManagement::build_tree_with_azure(&discoveries);
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.kind == ConnectionManagementNodeKind::SqlServersRoot)
        );
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.kind == ConnectionManagementNodeKind::AzureRoot)
        );
        assert!(
            tree.nodes
                .iter()
                .any(|n| n.kind == ConnectionManagementNodeKind::AzureDatabase)
        );
    }

    #[test]
    fn build_tree_with_azure_empty_discoveries_has_no_azure_root() {
        let tree = ConnectionManagement::build_tree_with_azure(&[]);
        assert!(
            !tree
                .nodes
                .iter()
                .any(|n| n.kind == ConnectionManagementNodeKind::AzureRoot)
        );
    }

    #[test]
    fn build_tree_with_azure_linked_database_has_linked_source() {
        let mut d = sample_azure_discovery("acct", "sub", "srv", "db");
        d.linked_profile_id = Some(Uuid::nil());
        let tree = ConnectionManagement::build_tree_with_azure(&[d]);
        let db_node = tree
            .nodes
            .iter()
            .find(|n| n.kind == ConnectionManagementNodeKind::AzureDatabase)
            .expect("should have AzureDatabase node");
        assert_eq!(
            db_node.source,
            sqlly_core::ConnectionManagementNodeSource::Linked
        );
    }

    #[test]
    fn compute_split_width_grows_from_default() {
        let scale = Theme::SCALE;
        let w = compute_split_width(250.0, 100.0, scale);
        assert!((w - (250.0 + 100.0 / scale)).abs() < f32::EPSILON);
    }

    #[test]
    fn compute_split_width_clamps_to_min() {
        let scale = Theme::SCALE;
        let w = compute_split_width(250.0, -100_000.0, scale);
        assert_eq!(w, 150.0);
    }

    #[test]
    fn compute_split_width_clamps_to_max() {
        let scale = Theme::SCALE;
        let w = compute_split_width(250.0, 100_000.0, scale);
        assert_eq!(w, 600.0);
    }

    #[test]
    fn compute_split_width_zero_delta_unchanged() {
        let scale = Theme::SCALE;
        let w = compute_split_width(250.0, 0.0, scale);
        assert_eq!(w, 250.0);
    }

    #[gpui::test]
    fn an_entity_in_use_is_kept_and_its_connections_named(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        let id = Uuid::new_v4();
        store.upsert_project(ProjectEntity {
            id,
            name: "Billing".into(),
            color_hex: None,
            image_path: None,
            safety: SafetyFeatures::default(),
        });
        let mut profile = sql_server_profile();
        profile.project = Some("Billing".into());
        store.add(profile.clone());
        let _store = crate::connection::TestStoreGuard::with(store);
        let (view, cx, _temp) = make_management(cx);
        let kind = EntityKind::Project;
        view.update_in(cx, |view, window, cx| {
            view.project = "Billing".into();
            view.select_entity(kind, id, window, cx);
            view.remove_entity(kind, window, cx);
            assert!(view.entity_status.contains(&profile.name));
            assert_eq!(view.entity_selected, Some(id));

            // The connection in the form next to it follows a new name.
            view.entity_name = "Invoices".into();
            view.save_entity(kind, window, cx);
            assert_eq!(view.project, "Invoices");
        });
        let saved = ConnectionStore::global().get(profile.id.0).unwrap();
        assert_eq!(saved.project.as_deref(), Some("Invoices"));
    }

    /// Answers the open file dialog with `path`.
    fn answer_file_dialog(cx: &mut gpui::VisualTestContext, path: &str) {
        cx.run_until_parked();
        cx.simulate_path_prompt_response(|_| Some(vec![path.into()]));
        cx.run_until_parked();
    }

    #[gpui::test]
    fn a_certificate_goes_only_to_the_connection_it_was_chosen_for(cx: &mut gpui::TestAppContext) {
        let (view, cx, _temp) = make_management(cx);
        let paths = |form: &ConnectionManagement| {
            [
                form.tls_ca_file.clone(),
                form.tls_client_cert_file.clone(),
                form.tls_client_key_file.clone(),
            ]
        };
        for (at, field) in [
            TlsPathField::Ca,
            TlsPathField::ClientCert,
            TlsPathField::ClientKey,
        ]
        .into_iter()
        .enumerate()
        {
            view.update_in(cx, |form, window, cx| {
                form.load_profile(postgres_profile(), window, cx);
                form.handle_browse_tls_file(field, window, cx);
            });
            answer_file_dialog(cx, "/certs/a.pem");
            view.read_with(cx, |form, _| assert_eq!(paths(form)[at], "/certs/a.pem"));

            view.update_in(cx, |form, window, cx| {
                form.load_profile(postgres_profile(), window, cx);
                form.handle_browse_tls_file(field, window, cx);
                form.load_profile(sql_server_profile(), window, cx);
            });
            answer_file_dialog(cx, "/certs/a.pem");
            view.read_with(cx, |form, _| {
                assert_eq!(paths(form), ["", "", ""], "another connection");
            });

            view.update_in(cx, |form, window, cx| {
                form.load_profile(postgres_profile(), window, cx);
                form.handle_browse_tls_file(field, window, cx);
                form.add_server(window, cx);
            });
            answer_file_dialog(cx, "/certs/a.pem");
            view.read_with(cx, |form, _| {
                assert_eq!(paths(form), ["", "", ""], "a new connection");
            });
        }
    }

    #[gpui::test]
    fn a_folder_goes_only_to_the_connection_it_was_chosen_for(cx: &mut gpui::TestAppContext) {
        let (view, cx, _temp) = make_management(cx);
        let lance = |path: &str| {
            ConnectionProfile::lance_local("Items", path, DatabaseType::Lance).unwrap()
        };
        view.update_in(cx, |form, window, cx| {
            form.load_profile(lance("/data/a.lance"), window, cx);
            form.handle_browse_lance_directory(window, cx);
        });
        answer_file_dialog(cx, "/data/new.lance");
        view.read_with(cx, |form, _| assert_eq!(form.server, "/data/new.lance"));

        let other = lance("/data/b.lance");
        let server = other.server.clone();
        view.update_in(cx, |form, window, cx| {
            form.load_profile(lance("/data/a.lance"), window, cx);
            form.handle_browse_lance_directory(window, cx);
            form.load_profile(other, window, cx);
        });
        answer_file_dialog(cx, "/data/new.lance");
        view.read_with(cx, |form, _| assert_eq!(form.server, server));
    }

    fn make_management(
        cx: &mut gpui::TestAppContext,
    ) -> (
        Entity<ConnectionManagement>,
        &mut gpui::VisualTestContext,
        tempfile::TempDir,
    ) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let registry = EntraAccountRegistryStore::from_path(temp.path().join("accounts.json"))
            .expect("registry opens on a temp path");
        let (view, cx) = cx.add_window_view(|window, cx| {
            ConnectionManagement::new(
                crate::service_router::ServiceRouter::new(sqlly_services::Services::new()),
                crate::log_console::DiagnosticLog::new(
                    crate::log_console::DiagnosticLogLevel::Error,
                ),
                registry,
                window,
                cx,
            )
        });
        (view, cx, temp)
    }

    fn in_memory_secret() -> SecretRef {
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        }
    }

    fn kusto_profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::auth_token(
            "help / Samples",
            "https://help.kusto.windows.net",
            443,
            in_memory_secret(),
        );
        profile.database_type = DatabaseType::Kusto;
        profile.database = Some("Samples".into());
        profile.environment = ConnectionEnvironment::Dev;
        profile
    }

    fn sql_server_profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "Warehouse reporting replica (East US 2)",
            "reporting-replica-eastus2.database.windows.net",
            "reporting_reader",
            in_memory_secret(),
        );
        profile.database_type = DatabaseType::SqlServer;
        profile.port = 1433;
        profile.database = Some("analytics".into());
        profile
    }

    fn postgres_profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "Analytics Postgres",
            "analytics-postgres.internal.example.com",
            "analyst",
            in_memory_secret(),
        );
        profile.database_type = DatabaseType::Postgres;
        profile.port = 5432;
        profile.database = Some("analytics".into());
        profile
    }

    fn assert_form_fits(cx: &mut gpui::VisualTestContext, what: &str, fields: &[&str]) {
        let card = cx
            .debug_bounds("dialog-card-cm-dialog")
            .expect("the dialog card is laid out");
        let edge = f32::from(card.right()) + 0.5;
        for selector in ["cm-form-pane", "cm-footer"] {
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} is laid out"));
            assert!(
                f32::from(bounds.right()) <= edge,
                "{what}: {selector} {bounds:?} runs past the dialog's right edge {card:?}"
            );
        }
        for field in fields {
            let selector: &'static str = Box::leak(format!("cm-field-{field}").into_boxed_str());
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("{what}: {selector} is laid out"));
            assert!(
                f32::from(bounds.right()) <= edge,
                "{what}: the {field} field {bounds:?} runs past the dialog's right edge {card:?}"
            );
            assert!(
                f32::from(bounds.size.width) >= Theme::scaled(FIELD_MIN_WIDTH) - 0.5,
                "{what}: the {field} field {bounds:?} is squeezed below its minimum"
            );
        }
    }

    #[gpui::test]
    fn a_pasted_strict_connection_string_stays_strict(cx: &mut gpui::TestAppContext) {
        let _guard = crate::localization::test_language(crate::localization::Language::English);
        keyring::mock::install();
        let (view, cx, _temp) = make_management(cx);
        view.update_in(cx, |form, window, cx| {
            for (encrypt, strict) in [("Strict", true), ("True", false)] {
                form.load_profile(sql_server_profile(), window, cx);
                let text = format!(
                    "Server=sql.example;Database=Sales;User Id=app;Password=x;Encrypt={encrypt}"
                );
                form.url_paste_input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                form.apply_pasted_url(window, cx);
                let built = form.build_profile(cx).unwrap();
                assert_eq!(built.uses_strict_tds(), strict, "{encrypt}");
            }
        });
    }

    #[test]
    fn a_pasted_strict_setting_wins_over_the_saved_connection() {
        use sqlly_core::ConnectionKind;
        let saved = sql_server_profile();
        let built = |pasted, encrypt| {
            let mut profile = sql_server_profile();
            profile.encrypt = encrypt;
            form::carry_unexposed_fields(&mut profile, &saved);
            form::apply_pasted_tls_direct(&mut profile, pasted);
            profile.tls_direct
        };
        assert!(!built(None, true));
        assert!(built(Some((ConnectionKind::Tds, true)), true));
        assert!(!built(Some((ConnectionKind::Tds, true)), false));
        // Pasted for another engine, which was then changed by hand.
        assert!(!built(Some((ConnectionKind::PostgresWire, true)), true));
    }

    // Regression (KC-N7): with a Kusto connection loaded, the form ran past
    // the dialog's right edge: Cluster URI, the inputs and the footer's Save
    // were cut off. The form pane, every field and the footer stay inside
    // the card at the default size and in a smaller window, for Kusto, SQL
    // Server and PostgreSQL forms alike.
    #[gpui::test]
    fn connection_form_stays_inside_the_dialog(cx: &mut gpui::TestAppContext) {
        let _guard = crate::localization::test_language(crate::localization::Language::English);
        keyring::mock::install();
        let (view, cx, _temp) = make_management(cx);
        let cases = [
            (
                "Kusto",
                kusto_profile(),
                vec!["Name", "Database engine", "Cluster URI", "Database"],
            ),
            (
                "SQL Server",
                sql_server_profile(),
                vec!["Name", "Host", "Port", "Database", "Username", "Password"],
            ),
            (
                "PostgreSQL",
                postgres_profile(),
                vec!["Name", "Host", "Database", "Username", "TLS"],
            ),
        ];
        for (engine, profile, fields) in cases {
            view.update_in(cx, |cm, window, cx| cm.load_profile(profile, window, cx));
            for (w, h) in [(1920.0, 1080.0), (1100.0, 760.0)] {
                cx.simulate_resize(gpui::size(px(w), px(h)));
                cx.run_until_parked();
                assert_form_fits(cx, &format!("{engine} at {w}x{h}"), &fields);
            }
        }
    }

    // KC-N9: the footer held five solid primary buttons. DESIGN.md allows
    // one primary action per surface: Save.
    #[test]
    fn the_connections_footer_has_one_primary_action() {
        let primaries: Vec<_> = FooterAction::ALL
            .into_iter()
            .filter(|action| action.is_primary())
            .collect();
        assert_eq!(primaries, vec![FooterAction::Save]);
    }

    // Regression (KC-N8): Escape did nothing in Connections & Settings. It
    // now closes a clean dialog, raises the unsaved-changes prompt on edits,
    // and answers that prompt with Keep editing.
    #[gpui::test]
    fn escape_closes_connections_and_settings_through_the_unsaved_prompt(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx, _temp) = make_management(cx);
        cx.update(|_, cx| {
            cx.bind_keys(crate::app::escape_key_bindings());
            cx.on_action(crate::app::handle_global_cancel_tab_switcher);
        });
        let cancelled = std::rc::Rc::new(std::cell::Cell::new(0));
        let seen = cancelled.clone();
        cx.update(|_, cx| {
            cx.subscribe(&view, move |_, event: &ConnectionManagementEvent, _| {
                if matches!(event, ConnectionManagementEvent::Cancelled) {
                    seen.set(seen.get() + 1);
                }
            })
            .detach();
        });
        cx.run_until_parked();

        view.update(cx, |cm, _| cm.dirty = true);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(cancelled.get(), 0, "unsaved edits are not thrown away");
        assert!(
            view.read_with(cx, |cm, _| cm.close_confirm),
            "the prompt is up"
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(
            !view.read_with(cx, |cm, _| cm.close_confirm),
            "Escape on the prompt keeps editing"
        );
        assert_eq!(cancelled.get(), 0);

        view.update(cx, |cm, _| cm.dirty = false);
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(cancelled.get(), 1, "Escape closes a clean dialog");
    }

    // Selecting a read-only Lance folder here said "Writes are enabled" and
    // saved it writable: loading reset the write choice for saved profiles.
    #[gpui::test]
    fn management_reopened_lance_profile_keeps_its_write_choice(cx: &mut gpui::TestAppContext) {
        let (view, cx, _temp) = make_management(cx);
        view.update_in(cx, |form, window, cx| {
            for writable in [false, true] {
                let mut profile = ConnectionProfile::lance_local(
                    "Items",
                    "/tmp/items.lance",
                    DatabaseType::Lance,
                )
                .unwrap();
                profile.block_all_but_select = !writable;
                profile.enforce_read_only = !writable;
                form.load_profile(profile, window, cx);
                assert_eq!(form.block_select, !writable);
                let built = form.build_profile(cx).unwrap();
                assert_eq!(built.block_all_but_select, !writable);
            }
        });
    }

    #[gpui::test]
    fn management_form_keeps_oracle_options(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let registry = EntraAccountRegistryStore::from_path(temp.path().join("accounts.json"))
            .expect("registry opens on a temp path");
        let (view, cx) = cx.add_window_view(|window, cx| {
            ConnectionManagement::new(
                crate::service_router::ServiceRouter::new(sqlly_services::Services::new()),
                crate::log_console::DiagnosticLog::new(
                    crate::log_console::DiagnosticLogLevel::Error,
                ),
                registry,
                window,
                cx,
            )
        });
        view.update_in(cx, |form, window, cx| {
            let mut profile = ConnectionProfile::sql_login(
                "Ora",
                "PROD_HIGH",
                "",
                sqlly_core::SecretRef::empty_in_memory(),
            );
            profile.database_type = DatabaseType::Oracle;
            profile.port = 1521;
            profile.oracle_options = Some(sqlly_core::OracleConnectionOptions {
                external_auth: true,
                tns_admin: Some("/tns".into()),
                ..Default::default()
            });
            let options = profile.oracle_options.clone();
            form.load_profile(profile, window, cx);
            let built = form.build_profile(cx).unwrap();
            assert_eq!(built.oracle_options, options);
            assert_eq!(built.authentication.username(), Some(""));

            form.apply_engine(DatabaseType::Postgres, window, cx);
            assert_eq!(form.build_profile(cx).unwrap().oracle_options, None);
        });
    }

    /// A pasted role that cannot be kept fills in nothing.
    #[gpui::test]
    fn a_pasted_model_with_a_misspelled_role_fills_nothing(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let registry = EntraAccountRegistryStore::from_path(temp.path().join("accounts.json"))
            .expect("registry opens on a temp path");
        let (view, cx) = cx.add_window_view(|window, cx| {
            ConnectionManagement::new(
                crate::service_router::ServiceRouter::new(sqlly_services::Services::new()),
                crate::log_console::DiagnosticLog::new(
                    crate::log_console::DiagnosticLogLevel::Error,
                ),
                registry,
                window,
                cx,
            )
        });
        view.update_in(cx, |form, window, cx| {
            let before = form.server.clone();
            for option in ["Role=West", "CustomData=ann"] {
                let text = format!("Data Source=https://bi.example/olap/msmdpump.dll;{option}");
                form.url_paste_input
                    .update(cx, |input, cx| input.set_value(text, window, cx));
                form.apply_pasted_url(window, cx);
                assert_eq!(form.server, before);
                let name = option.split_once('=').unwrap().0;
                assert!(
                    form.status_message.contains(name),
                    "{}",
                    form.status_message
                );
            }
        });
    }

    /// The form was filled before another window saved the same connection.
    /// Saving it as it stands would bring the old roles back.
    #[gpui::test]
    fn a_form_from_before_another_save_asks_first(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let registry = EntraAccountRegistryStore::from_path(temp.path().join("accounts.json"))
            .expect("registry opens on a temp path");
        let mut old = ConnectionProfile::sql_login(
            "Two windows",
            "https://bi.example/olap/msmdpump.dll",
            "",
            sqlly_core::SecretRef::empty_in_memory(),
        );
        old.database_type = sqlly_core::DatabaseType::AnalysisServices;
        let store = ConnectionStore::global();
        store.add_unsaved(old.clone());
        let (view, cx) = cx.add_window_view(|window, cx| {
            ConnectionManagement::new(
                crate::service_router::ServiceRouter::new(sqlly_services::Services::new()),
                crate::log_console::DiagnosticLog::new(
                    crate::log_console::DiagnosticLogLevel::Error,
                ),
                registry,
                window,
                cx,
            )
        });
        view.update_in(cx, |form, window, cx| {
            form.load_profile(old.clone(), window, cx)
        });
        let mut newer = old.clone();
        newer.semantic_model = sqlly_core::SemanticModelSettings::from_text("West", "");
        newer.server = "https://new.example/olap/msmdpump.dll".into();
        store.update(old.id.0, newer.clone());
        view.update_in(cx, |form, _, cx| {
            assert!(!form.save_profile(cx), "saved over the newer edit");
            assert!(
                form.status_message.contains("changed"),
                "{}",
                form.status_message
            );
        });
        assert_eq!(store.get(old.id.0).unwrap().server, newer.server);
        // Saving again after being told is a decision.
        view.update_in(cx, |form, _, cx| {
            assert!(form.save_profile(cx), "{}", form.status_message);
        });
        // The short form has no role fields, so it leaves the role alone.
        let now = store.get(old.id.0).unwrap();
        assert_eq!(now.server, old.server);
        assert_eq!(now.semantic_model, newer.semantic_model);
        // Its own save is not another window's.
        view.update_in(cx, |form, _, cx| {
            assert!(form.save_profile(cx), "{}", form.status_message);
        });
        store.remove(old.id.0);
    }

    /// The short form takes a password too, so it warns like the full editor.
    #[gpui::test]
    fn the_short_form_warns_about_a_readable_password(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let registry = EntraAccountRegistryStore::from_path(temp.path().join("accounts.json"))
            .expect("registry opens on a temp path");
        let (view, cx) = cx.add_window_view(|window, cx| {
            ConnectionManagement::new(
                crate::service_router::ServiceRouter::new(sqlly_services::Services::new()),
                crate::log_console::DiagnosticLog::new(
                    crate::log_console::DiagnosticLogLevel::Error,
                ),
                registry,
                window,
                cx,
            )
        });
        let mut shown = |server: &str| {
            let mut profile =
                ConnectionProfile::sql_login("Model", server, "ann", in_memory_secret());
            profile.database_type = DatabaseType::AnalysisServices;
            view.update_in(cx, |form, window, cx| {
                form.load_profile(profile, window, cx);
                cx.notify();
            });
            cx.run_until_parked();
            (
                cx.debug_bounds("model-address-warning").is_some(),
                cx.debug_bounds("model-address-hint").is_some(),
            )
        };
        assert_eq!(shown("http://bi.example/olap/msmdpump.dll"), (true, false));
        assert_eq!(shown("https://bi.example/olap/msmdpump.dll"), (false, true));
        assert_eq!(shown("http://127.0.0.1/olap/msmdpump.dll"), (false, true));
        assert_eq!(shown("bi.example"), (false, false), "its error says why");
    }

    #[gpui::test]
    fn management_lance_engine_switch_matches_modal_safe_profile(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let temp = tempfile::tempdir().unwrap();
        let registry = EntraAccountRegistryStore::from_path(temp.path().join("accounts.json"))
            .expect("registry opens on a temp path");
        let (view, cx) = cx.add_window_view(|window, cx| {
            ConnectionManagement::new(
                crate::service_router::ServiceRouter::new(sqlly_services::Services::new()),
                crate::log_console::DiagnosticLog::new(
                    crate::log_console::DiagnosticLogLevel::Error,
                ),
                registry,
                window,
                cx,
            )
        });
        view.update_in(cx, |form, window, cx| {
            for (engine, directory) in [
                (DatabaseType::Lance, "/tmp/数据/table.lance"),
                (DatabaseType::LanceDb, r"C:\data\embedded"),
            ] {
                form.name = "Local vectors".into();
                form.server = directory.into();
                form.username = "old-user".into();
                form.startup_sql = "DELETE FROM vectors".into();
                form.password
                    .update(cx, |input, cx| input.set_value("old-password", window, cx));
                form.apply_engine(engine, window, cx);

                assert_eq!(form.database, "main");
                assert_eq!(form.database_input.read(cx).value(), "main");
                assert!(form.username.is_empty());
                assert_eq!(form.username_input.read(cx).value(), "");
                assert_eq!(form.password.read(cx).value(), "");
                assert!(form.block_select);
                assert!(!form.rollback);
                assert!(form.startup_sql.is_empty());
                assert_eq!(form.startup_sql_input.read(cx).value(), "");
                assert!(!form.encrypt);
                assert_eq!(form.tls_mode, TlsMode::Disable);

                let profile = form.build_profile(cx).unwrap();
                assert_eq!(profile.name, "Local vectors");
                assert_eq!(profile.server, directory);
                assert_eq!(profile.database_type, engine);
                assert_eq!(profile.port, 0);
                assert_eq!(profile.database.as_deref(), Some("main"));
                assert!(profile.block_all_but_select);
                assert!(profile.enforce_read_only);
                assert!(!profile.auto_wrap_rollback);
                assert_eq!(profile.startup_sql, None);
                assert_eq!(profile.route, sqlly_core::ConnectionRoute::Direct);
                assert!(profile.transport.is_empty());
                assert!(!profile.encrypt);
                assert_eq!(profile.effective_tls_mode(), TlsMode::Disable);
                assert!(profile.validate_lance_local().is_empty());
                assert!(
                    profile
                        .authentication
                        .secret_ref()
                        .unwrap()
                        .is_empty_in_memory()
                );
                let mut expected =
                    ConnectionProfile::lance_local("Local vectors", directory, engine).unwrap();
                expected.id.0 = profile.id.0;
                assert_eq!(
                    serde_json::to_value(&profile).unwrap(),
                    serde_json::to_value(&expected).unwrap()
                );
            }

            // Clearing Select-only is the explicit write opt-in: the local
            // profile saves and opens writable, with no runtime read-only.
            form.block_select = false;
            let writable = form.build_profile(cx).unwrap();
            assert!(!writable.block_all_but_select);
            assert!(!writable.enforce_read_only);
            assert!(writable.validate_lance().is_empty());
            assert!(writable.validate_lance_local_writable().is_empty());
            form.block_select = true;

            form.database_type = DatabaseType::Lance;
            form.server = "/tmp/not-a-dataset".into();
            let error = form.build_profile(cx).unwrap_err();
            assert!(error.contains(".lance"), "{error}");
            assert!(
                form.validation_errors(cx)
                    .iter()
                    .any(|error| error.contains(".lance"))
            );
        });
    }

    #[test]
    fn carry_unexposed_fields_keeps_the_roles_of_a_semantic_model() {
        let mut source =
            ConnectionStore::create_sql_login("m", "s", 443, None, "u", "", true, false);
        source.database_type = DatabaseType::AnalysisServices;
        source.semantic_model = Some(sqlly_core::SemanticModelSettings {
            roles: vec!["West".into()],
            ..Default::default()
        });
        let mut rebuilt =
            ConnectionStore::create_sql_login("m", "s", 443, None, "u", "", true, false);
        rebuilt.database_type = DatabaseType::AnalysisServices;
        form::carry_unexposed_fields(&mut rebuilt, &source);
        assert_eq!(rebuilt.semantic_model, source.semantic_model);

        rebuilt.database_type = DatabaseType::Postgres;
        rebuilt.semantic_model = None;
        form::carry_unexposed_fields(&mut rebuilt, &source);
        assert_eq!(rebuilt.semantic_model, None);
    }

    #[test]
    fn carry_unexposed_fields_never_adds_transport_to_lance() {
        let mut source =
            ConnectionStore::create_sql_login("source", "db", 5432, None, "u", "", true, false);
        source.route = sqlly_core::connection::ConnectionRoute::ViaRelay {
            relay_device_id: "device".into(),
            pair_id: "pair".into(),
            relay_hint: None,
        };
        source.tunnel_profile = Some(Uuid::new_v4());
        source.confirm_data_changes = true;
        source.allow_unbounded_mutations = false;
        source.rollback_policy_defaulted = true;
        let mut profile =
            ConnectionProfile::lance_local("raw", "/tmp/table.lance", DatabaseType::Lance).unwrap();
        form::carry_unexposed_fields(&mut profile, &source);
        assert_eq!(profile.route, sqlly_core::ConnectionRoute::Direct);
        assert_eq!(profile.tunnel_profile, None);
        assert!(profile.transport.is_empty());
        assert!(!profile.confirm_data_changes);
        assert!(profile.allow_unbounded_mutations);
        assert!(!profile.rollback_policy_defaulted);
        assert!(profile.validate_lance_local().is_empty());
    }
}

#[cfg(test)]
mod auth_mode_engine_change_tests {
    use super::AuthMode;
    use sqlly_core::DatabaseType;

    /// A form that opened on Kusto and is switched to SQL Server does not
    /// keep Kusto's Entra default or a pasted token: it starts on SQL login.
    #[test]
    fn leaving_kusto_for_sql_server_resets_the_sign_in() {
        for held in [AuthMode::EntraBrowser, AuthMode::AuthToken] {
            assert_eq!(
                held.after_engine_change(DatabaseType::Kusto, DatabaseType::SqlServer),
                AuthMode::SqlLogin,
                "{held:?}"
            );
            assert_eq!(
                held.after_engine_change(DatabaseType::Kusto, DatabaseType::AzureSqlDatabase),
                AuthMode::SqlLogin,
                "{held:?}"
            );
        }
    }

    /// A sign-in the new engine cannot use never survives the switch.
    #[test]
    fn an_unsupported_sign_in_falls_back_to_the_engine_default() {
        assert_eq!(
            AuthMode::AuthToken
                .after_engine_change(DatabaseType::Postgres, DatabaseType::SqlServer),
            AuthMode::SqlLogin
        );
        assert_eq!(
            AuthMode::Integrated
                .after_engine_change(DatabaseType::SqlServer, DatabaseType::AzureSqlDatabase),
            AuthMode::SqlLogin
        );
        assert_eq!(
            AuthMode::SqlLogin.after_engine_change(DatabaseType::SqlServer, DatabaseType::Kusto),
            AuthMode::EntraBrowser
        );
    }

    /// A choice the user made on SQL Server carries over to Azure SQL.
    #[test]
    fn sql_server_family_keeps_a_chosen_sign_in() {
        assert_eq!(
            AuthMode::EntraBrowser
                .after_engine_change(DatabaseType::SqlServer, DatabaseType::AzureSqlDatabase),
            AuthMode::EntraBrowser
        );
        assert_eq!(
            AuthMode::Integrated
                .after_engine_change(DatabaseType::Postgres, DatabaseType::SqlServer),
            AuthMode::Integrated
        );
    }
}
