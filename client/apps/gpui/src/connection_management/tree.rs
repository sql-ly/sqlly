use super::*;
use sqlly_core::ConnectionManagementNodeKind;

impl ConnectionManagement {
    /// Expand the section roots so the tree is usable on first open.
    pub(super) fn expand_defaults(&mut self) {
        for root in self.tree.children_of(None) {
            self.expanded.insert(root.id.0.clone());
            for child in self.tree.children_of(Some(&root.id)) {
                self.expanded.insert(child.id.0.clone());
            }
        }
    }

    /// Rebuild the management tree from the persisted connection store. Each
    /// saved profile becomes a registered server keyed by its stable profile
    /// id so the tree can route a selection back to the profile.
    pub(super) fn build_tree() -> ConnectionManagementTree {
        Self::build_tree_from(ConnectionStore::global())
    }

    /// Rebuild the management tree, merging saved profiles with Azure
    /// discoveries.
    pub(super) fn build_tree_with_azure(
        discoveries: &[AzureSqlDiscovery],
    ) -> ConnectionManagementTree {
        let mut tree = Self::build_tree_from(ConnectionStore::global());
        if !discoveries.is_empty() {
            let azure_tree = ConnectionManagementTree::from_azure_discoveries(discoveries);
            tree.nodes.extend(azure_tree.nodes);
        }
        localize_tree_labels(&mut tree);
        tree
    }

    /// Build the management tree from a given connection store. Separated from
    /// [`build_tree`](Self::build_tree) so the grouping logic is testable
    /// against a temp-file-backed store without touching the real config dir.
    pub(super) fn build_tree_from(store: &ConnectionStore) -> ConnectionManagementTree {
        let profiles = store.list();
        let mut registered = RegisteredServerStore::new();
        for profile in &profiles {
            let id = profile.id.0;
            let mut server = RegisteredServer::new(profile.name.clone(), profile.clone());
            server.id = id;
            let _ = registered.add_server(server);
        }
        let mut tree = ConnectionManagementTree::from_registered_servers(&registered);
        tag_relay_routes(&mut tree, &profiles);
        tag_connection_health(&mut tree, &profiles);
        localize_tree_labels(&mut tree);
        tree
    }

    pub(crate) fn refresh_tree(&mut self, cx: &mut Context<Self>) {
        let known = self
            .tree
            .children_of(None)
            .into_iter()
            .map(|root| root.id.0.clone())
            .collect::<HashSet<_>>();
        self.tree = Self::build_tree_with_azure(&self.azure_discoveries);
        // A section that was not there before opens like those of a new dialog.
        for root in self.tree.children_of(None) {
            if !known.contains(&root.id.0) {
                self.expanded.insert(root.id.0.clone());
                for child in self.tree.children_of(Some(&root.id)) {
                    self.expanded.insert(child.id.0.clone());
                }
            }
        }
        cx.notify();
    }

    fn select_node(&mut self, id: String, window: &mut Window, cx: &mut Context<Self>) {
        self.selected = Some(id.clone());

        // Find the clicked node. If it is an Azure database, emit a link event
        // instead of trying to load a saved profile.
        let node = self.tree.nodes.iter().find(|n| n.id.0 == id);
        if let Some(n) = node
            && matches!(
                n.kind,
                sqlly_core::ConnectionManagementNodeKind::AzureDatabase
            )
            && let Some(database_id) = &n.resource_id
            && let Some(d) = self
                .azure_discoveries
                .iter()
                .find(|d| &d.database_id == database_id)
        {
            cx.emit(ConnectionManagementEvent::LinkAzureDatabase(d.clone()));
            return;
        }

        let profile =
            profile_for_node(&self.tree, &id).and_then(|pid| ConnectionStore::global().get(pid));
        if let Some(profile) = profile {
            self.load_profile(profile, window, cx);
        } else {
            cx.notify();
        }
    }

    /// Keys that reach the dialog itself (no text field focused). Enter on
    /// the selected tree row opens that connection in the form (or expands a
    /// grouping row). Handled keys stop here so they never travel on to the
    /// workbench behind the modal.
    pub(super) fn handle_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus_handle.is_focused(window) {
            return;
        }
        let m = &event.keystroke.modifiers;
        if m.control || m.alt || m.platform || m.function || m.shift {
            return;
        }
        if event.keystroke.key.as_str() != "enter" || self.pane != WorkspacePane::Connections {
            return;
        }
        cx.stop_propagation();
        let Some(id) = self.selected.clone() else {
            return;
        };
        if profile_for_node(&self.tree, &id).is_some() {
            self.select_node(id, window, cx);
        } else if self
            .tree
            .nodes
            .iter()
            .any(|n| n.parent.as_ref().is_some_and(|p| p.0 == id))
        {
            self.toggle_expand(id.clone(), cx);
            self.select_node(id, window, cx);
        }
    }

    fn toggle_expand(&mut self, id: String, cx: &mut Context<Self>) {
        if self.expanded.remove(&id) {
            // was present → now collapsed
        } else {
            self.expanded.insert(id);
        }
        cx.notify();
    }

    // ----- workspace panes -----

    fn render_row(&mut self, plan: RowPlan, idx: usize, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let indent = plan.depth as f32 * s(TREE_LEVEL_INDENT);
        let is_selected = self.selected.as_deref() == Some(plan.id.as_str());
        let id = plan.id.clone();
        let has_children = plan.has_children;
        let is_expanded = self.expanded.contains(&plan.id);
        let arrow = has_children.then(|| crate::icons::disclosure_chevron(is_expanded));
        let label = plan.label.clone();
        let badges = plan.badges.clone();

        div()
            .id(("cm-row", idx))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(4.0)))
            .h(px(s(22.0)))
            .pl(px(indent))
            .pr(px(s(8.0)))
            .cursor(gpui::CursorStyle::PointingHand)
            .bg(if is_selected {
                Theme::accent().opacity(0.3)
            } else {
                Theme::sidebar_bg()
            })
            .hover(|st| st.bg(Theme::border()))
            .text_size(px(Theme::font_size()))
            .text_color(if is_selected {
                Theme::text()
            } else {
                Theme::text_dim()
            })
            .child(
                div()
                    .w(px(s(17.5)))
                    .flex()
                    .items_center()
                    .justify_center()
                    .children(arrow),
            )
            .child(div().flex_1().child(label))
            .children(badges.iter().map(|b| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.67)))
                    .text_color(match b.as_str() {
                        "healthy" => Theme::success(),
                        "failed" => Theme::error(),
                        _ => Theme::text_dim(),
                    })
                    .px(px(s(4.0)))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(px(s(2.0)))
                    .child(match b.as_str() {
                        "healthy" => {
                            crate::localization::text("connections.management.healthy_badge")
                        }
                        "failed" => {
                            crate::localization::text("connections.management.failed_badge")
                        }
                        "untested" => {
                            crate::localization::text("connections.management.untested_badge")
                        }
                        "via relay" => {
                            crate::localization::text("connections.management.relay_badge")
                        }
                        "SELECT only" => {
                            crate::localization::text("connections.management.select_only_badge")
                        }
                        "Approved changes only" => crate::localization::text(
                            "connections.management.approved_changes_badge",
                        ),
                        "Rollback wrap" => {
                            crate::localization::text("connections.management.rollback_badge")
                        }
                        "Linked" => {
                            crate::localization::text("connections.management.linked_badge")
                        }
                        "Discovered" => {
                            crate::localization::text("connections.management.discovered_badge")
                        }
                        _ => b.clone(),
                    })
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, window, cx| {
                    // Rows are not inputs: keep keyboard focus on the dialog so
                    // Enter and Ctrl+Z after a click act here, not in the query
                    // editor behind the modal.
                    window.focus(&this.focus_handle, cx);
                    if has_children {
                        this.toggle_expand(id.clone(), cx);
                    }
                    this.select_node(id.clone(), window, cx);
                }),
            )
            .into_any_element()
    }

    /// The Connections pane: server list + split divider + grouped-card
    /// editor. This is the former single-purpose dialog body, restyled into
    /// System Settings-style inset groups.
    pub(super) fn render_connections_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // A relay proxy's listing is read-only: the footer's add/remove/
        // duplicate all disable, matching every other entry point.
        let proxied = crate::connection::connections_are_proxied();
        #[cfg(not(target_arch = "wasm32"))]
        if self.aws_profile_select_stale && !self.database_type.is_lance() {
            self.sync_aws_profile_select(window, cx);
        }
        let s = Theme::scaled;

        // ----- Build the tree render plan under an immutable borrow -----
        let parent_ids: HashSet<String> = self
            .tree
            .nodes
            .iter()
            .filter_map(|n| n.parent.as_ref().map(|p| p.0.clone()))
            .collect();
        let query = self.search.trim().to_lowercase();
        let mut plans: Vec<RowPlan> = Vec::new();
        walk(&self.tree, &self.expanded, None, 0, &parent_ids, &mut plans);
        let searching = !query.is_empty();
        if searching {
            plans.retain(|p| p.label.to_lowercase().contains(&query));
        }
        let tree_content_width = connection_tree_content_width(&plans);

        // ----- Snapshot form state for rendering -----
        let environment = self.environment;
        let auth_mode = self.auth_mode;
        let file_engine = crate::engine_form::is_file_engine(self.database_type);
        let lance_engine = self.database_type.is_lance();
        let lance_cloud = lance_engine && self.lance_cloud.read(cx).is_active();
        let lance_testing = self.lance_cloud.read(cx).is_testing();
        let iam_tls = matches!(
            auth_mode,
            AuthMode::AwsRdsIam
                | AuthMode::GcpCloudSqlIam
                | AuthMode::PgOAuth
                | AuthMode::PgOAuthToken
        );
        let tls_required = self.database_type.requires_tls() || iam_tls;
        let encrypt = self.encrypt || tls_required;
        let trust = self.trust;
        let block_select = self.block_select;
        let approved_changes = self.approved_changes;
        let rollback = self.rollback;
        let editing_id = self.editing_id;
        let test_result = self.test_result.clone();
        let test_success = self.test_success;
        let status_message = self.status_message.clone();
        let health_message = editing_id
            .and_then(|id| ConnectionStore::global().get(id))
            .map(|profile| connection_health_description(&profile, chrono::Utc::now()));
        let errors = self.validation_errors(cx);
        let can_save = errors.is_empty();

        let search = Input::new(&self.search_input).cleanable(true);
        let name = Input::new(&self.name_input);
        let server = Input::new(&self.server_input);
        let port = Input::new(&self.port_input).disabled(file_engine);
        let engine = Select::new(&self.engine_select).menu_max_h(px(Theme::scaled(260.0)));
        let database = Input::new(&self.database_input);
        // A saved account owns both credentials: the username is the account's
        // and the password lives in the keychain, so neither field is the
        // user's to edit here. Clicking the chosen account again releases them.
        let account_locked = self.connection_sql_account.is_some();
        let username = Input::new(&self.username_input).disabled(account_locked);
        let aws_region = Input::new(&self.aws_region_input);
        #[cfg(not(target_arch = "wasm32"))]
        let aws_profile = Select::new(&self.aws_profile_select);
        let password = Input::new(&self.password)
            .mask_toggle()
            .disabled(account_locked);
        let statement_timeout = Input::new(&self.statement_timeout_input);
        let startup_sql =
            Textarea::new(&self.startup_sql_input).font_family(Theme::editor_font_family());
        let notes = Textarea::new(&self.notes_input);
        let timeout = Input::new(&self.timeout_input);
        let client_select =
            Self::field_control(Select::new(&self.client_select).placeholder(none_choice()));
        let project_select =
            Self::field_control(Select::new(&self.project_select).placeholder(none_choice()));

        // Build the tree rows (mutable borrow needed for cx.listener).
        let rows: Vec<AnyElement> = plans
            .into_iter()
            .enumerate()
            .map(|(i, p)| self.render_row(p, i, cx))
            .collect();

        // ----- Left pane: search + tree + add/remove footer -----
        let left_pane = div()
            .w(px(s(self.split_left_width)))
            .h_full()
            .min_h_0()
            .flex()
            .flex_col()
            .bg(Theme::sidebar_bg())
            .border_r_0()
            .child(div().p(px(s(8.0))).child(search))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .id("cm_tree")
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_scroll()
                                    .track_scroll(&self.connection_tree_scroll)
                                    .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                                    .child(if rows.is_empty() {
                                        div()
                                            .p(px(s(12.0)))
                                            .text_size(px(Theme::font_size()))
                                            .text_color(Theme::text_dim())
                                            .child(crate::localization::text(if searching {
                                                "connections.management.no_filtered_connections"
                                            } else {
                                                "connections.management.no_connections"
                                            }))
                                            .into_any_element()
                                    } else {
                                        div()
                                            .min_w(px(s(tree_content_width)))
                                            .flex()
                                            .flex_col()
                                            .children(rows)
                                            .into_any_element()
                                    }),
                            )
                            .child(Self::horizontal_scrollbar(
                                "cm-tree-horizontal-scrollbar",
                                &self.connection_tree_scroll,
                            )),
                    )
                    .child(Self::vertical_scrollbar(
                        "cm-tree-vertical-scrollbar",
                        &self.connection_tree_scroll,
                    )),
            )
            .child(
                // Swift-parity +/− footer: + resets the form for a new
                // connection, − deletes the selected saved connection.
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(4.0)))
                    .p(px(s(6.0)))
                    .border_t_1()
                    .border_color(Theme::border())
                    .child(Self::list_footer_button(
                        "cm-list-add",
                        "+",
                        !proxied,
                        cx,
                        Self::handle_add_server,
                    ))
                    .child(Self::list_footer_button(
                        "cm-list-remove",
                        "\u{2212}",
                        editing_id.is_some() && !proxied,
                        cx,
                        Self::handle_delete,
                    ))
                    // ⧉ loads an unsaved copy of the selected connection into
                    // the form; it follows the same gating as −, since only a
                    // saved connection can be duplicated.
                    .child(Self::list_footer_button(
                        "cm-list-duplicate",
                        "\u{29C9}",
                        editing_id.is_some() && !proxied,
                        cx,
                        Self::handle_duplicate,
                    )),
            );

        // ----- Split divider -----
        let split_divider = div()
            .id("cm-split-handle")
            .w(px(s(6.0)))
            .h_full()
            .flex()
            .flex_none()
            .cursor(gpui::CursorStyle::ResizeLeftRight)
            .bg(Theme::border())
            .hover(|st| st.bg(Theme::text_dim()))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(Self::handle_split_resize_start),
            );

        // ----- Right pane: grouped-card form (System Settings style) -----
        let env_segmented = Self::render_segmented(
            "env",
            &[
                ("PROD", ConnectionEnvironment::Production),
                ("STAGE", ConnectionEnvironment::Staging),
                ("TEST", ConnectionEnvironment::Test),
                ("DEV", ConnectionEnvironment::Dev),
                ("LOCAL", ConnectionEnvironment::Local),
            ],
            environment,
            cx,
        );
        let auth_segmented = Self::render_auth_segmented(cx, auth_mode, self.database_type);

        let host_error = match self.host_validation {
            HostValidationResult::Valid | HostValidationResult::Empty => None,
            HostValidationResult::InvalidHost
                if crate::engine_form::is_warehouse(self.database_type) =>
            {
                Some(
                    crate::connection_editor_warehouse::WarehouseIssue::Host(self.database_type)
                        .message(),
                )
            }
            HostValidationResult::InvalidHost => Some(crate::localization::text(
                "connections.management.invalid_host",
            )),
            HostValidationResult::InvalidInstance => Some(crate::localization::text(
                "connections.management.invalid_instance",
            )),
            HostValidationResult::InvalidModelAddress => {
                crate::semantic_model::form::address_error(&self.server)
            }
            HostValidationResult::InvalidClusterUri => Some(crate::localization::format(
                "connections.management.invalid_cluster_uri",
                &[("example", crate::engine_form::CLUSTER_URI_SHAPE)],
            )),
        };

        let oracle_external = self.oracle_form.read(cx).external_auth();
        let mut auth_rows: Vec<AnyElement> = if file_engine {
            vec![Self::card_row_stacked(
                &crate::localization::text("connections.management.credentials_section"),
                div()
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(crate::engine_form::file_engine_credentials_note(
                        self.database_type,
                    ))
                    .into_any_element(),
            )]
        } else if auth_mode == AuthMode::Warehouse {
            let host = self.server.clone();
            self.warehouse_form
                .update(cx, |form, _| form.set_server_host(host));
            vec![
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .child(self.warehouse_form.clone())
                    .into_any_element(),
            ]
        } else if oracle_external {
            Vec::new()
        } else {
            vec![Self::card_row_stacked(
                &crate::localization::text("connections.management.auth_mode_label"),
                auth_segmented,
            )]
        };
        if !file_engine && auth_mode == AuthMode::SqlLogin && !oracle_external {
            let fields = crate::engine_form::sign_in_fields(
                self.database_type,
                "connections.management.username_label",
                "connections.management.password_label",
            );
            if fields.secret.is_some() {
                auth_rows.push(self.render_sql_account_choices(cx));
            }
            if let Some(label) = fields.user {
                auth_rows.push(Self::card_row(
                    &crate::localization::text(label),
                    Self::field_control(username),
                ));
            }
            if let Some(label) = fields.secret {
                auth_rows.push(Self::card_row(
                    &crate::localization::text(label),
                    Self::field_control(password),
                ));
            }
        } else if !file_engine && auth_mode == AuthMode::AuthToken {
            auth_rows.push(Self::card_row(
                &crate::localization::text("connections.management.auth_token_label"),
                Self::field_control(password),
            ));
            auth_rows.push(
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "connections.management.auth_token_hint",
                    ))
                    .into_any_element(),
            );
        } else if !file_engine && auth_mode == AuthMode::Integrated {
            auth_rows.push(
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "connections.management.windows_credentials_hint",
                    ))
                    .into_any_element(),
            );
        } else if !file_engine && auth_mode == AuthMode::EntraBrowser {
            auth_rows.push(
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        if self.database_type == DatabaseType::CosmosDb {
                            "connections.editor.cosmos_entra_hint"
                        } else {
                            "connections.management.entra_credentials_hint"
                        },
                    ))
                    .into_any_element(),
            );
            auth_rows.push(self.render_entra_binding_rows(cx));
        } else if !file_engine && auth_mode == AuthMode::AwsRdsIam {
            if !self.database_type.is_document_store() {
                auth_rows.push(Self::card_row(
                    &crate::localization::text("connections.management.database_user_label"),
                    Self::field_control(username),
                ));
            }
            auth_rows.push(Self::card_row(
                &crate::localization::text("connections.management.region_label"),
                Self::field_control(aws_region),
            ));
            #[cfg(not(target_arch = "wasm32"))]
            auth_rows.push(Self::card_row(
                &crate::localization::text("connections.management.aws_profile_label"),
                Self::field_control(aws_profile),
            ));
            auth_rows.push(self.render_aws_iam_hint());
        } else if !file_engine && matches!(auth_mode, AuthMode::PgOAuth | AuthMode::PgOAuthToken) {
            // The secret's keyring id rides in `connection_sql_account`
            // here, so the role field is never locked by it.
            auth_rows.push(Self::card_row(
                &crate::localization::text("connections.management.pg_oauth_user_label"),
                Self::field_control(Input::new(&self.username_input)),
            ));
            if auth_mode == AuthMode::PgOAuth {
                for (key, input) in [
                    (
                        "connections.management.pg_oauth_client_id_label",
                        &self.pg_oauth_client_id_input,
                    ),
                    (
                        "connections.management.pg_oauth_issuer_label",
                        &self.pg_oauth_issuer_input,
                    ),
                    (
                        "connections.management.pg_oauth_scope_label",
                        &self.pg_oauth_scope_input,
                    ),
                ] {
                    auth_rows.push(Self::card_row(
                        &crate::localization::text(key),
                        Self::field_control(Input::new(input)),
                    ));
                }
            }
            auth_rows.push(Self::card_row(
                &crate::localization::text(if auth_mode == AuthMode::PgOAuth {
                    "connections.management.pg_oauth_client_secret_label"
                } else {
                    "connections.management.pg_oauth_token_label"
                }),
                Self::field_control(password),
            ));
            auth_rows.push(
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        if auth_mode == AuthMode::PgOAuth {
                            "connections.management.pg_oauth_hint"
                        } else {
                            "connections.management.pg_oauth_token_hint"
                        },
                    ))
                    .into_any_element(),
            );
        } else if !file_engine && auth_mode == AuthMode::GcpCloudSqlIam {
            auth_rows.push(Self::card_row(
                &crate::localization::text("connections.management.iam_user_label"),
                Self::field_control(username),
            ));
            #[cfg(not(target_arch = "wasm32"))]
            auth_rows.push(self.render_gcp_adc_status_row(cx));
            auth_rows.push(
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "connections.management.gcp_iam_hint",
                    ))
                    .into_any_element(),
            );
        }

        if let Some(note) = crate::engine_form::store_note(self.database_type) {
            auth_rows.push(
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .whitespace_normal()
                    .child(note)
                    .into_any_element(),
            );
        }
        if self.database_type == DatabaseType::Kusto {
            let server = self.server.clone();
            self.kusto_form
                .update(cx, |form, _| form.sync(&server, auth_mode));
            auth_rows.push(
                div()
                    .px(px(s(12.0)))
                    .py(px(s(8.0)))
                    .child(self.kusto_form.clone())
                    .into_any_element(),
            );
        }

        let database_control = self.render_database_control(database, cx);

        // Safety: profile-level toggles, then any flags forced on by the
        // assigned client / project / environment entities (Swift's
        // force-down), shown checked + locked.
        let mut safety_rows: Vec<AnyElement> =
            if crate::engine_form::uses_tls_modes(self.database_type) {
                // PostgreSQL/MySQL: the four-way TLS mode select plus the CA /
                // client-certificate / client-key path rows replace the two
                // legacy checkboxes.
                vec![
                    Self::card_row(
                        &crate::localization::text("connections.management.tls_label"),
                        Select::new(&self.tls_mode_select).into_any_element(),
                    ),
                    self.tls_path_row(
                        &crate::localization::text("connections.management.ca_file_label"),
                        TlsPathField::Ca,
                        "cm-tls-browse-ca",
                        cx,
                    ),
                    self.tls_path_row(
                        &crate::localization::text(
                            "connections.management.client_certificate_label",
                        ),
                        TlsPathField::ClientCert,
                        "cm-tls-browse-cert",
                        cx,
                    ),
                    self.tls_path_row(
                        &crate::localization::text("connections.management.client_key_label"),
                        TlsPathField::ClientKey,
                        "cm-tls-browse-key",
                        cx,
                    ),
                ]
            } else if self.database_type == DatabaseType::Oracle || self.database_type.is_dax() {
                // Oracle's TLS settings are in its own card; the two boxes
                // below never reached its driver. A semantic model's address
                // says http or https.
                Vec::new()
            } else {
                vec![
                    Self::card_row(
                        &crate::localization::text(
                            "connections.management.encrypt_connection_label",
                        ),
                        Self::render_checkbox(
                            "cb-encrypt",
                            "",
                            encrypt,
                            tls_required,
                            cx,
                            Self::toggle_encrypt,
                        ),
                    ),
                    Self::card_row(
                        &crate::localization::text(
                            "connections.management.trust_certificate_label",
                        ),
                        Self::render_checkbox("cb-trust", "", trust, false, cx, Self::toggle_trust),
                    ),
                ]
            };
        safety_rows.extend([
            Self::card_row(
                &crate::localization::text("connections.management.select_only_label"),
                Self::render_checkbox(
                    "cb-block",
                    "",
                    block_select,
                    false,
                    cx,
                    Self::toggle_block_select,
                ),
            ),
            Self::card_row(
                &crate::localization::text("connections.management.approved_changes_label"),
                Self::render_checkbox(
                    "cb-approved-changes",
                    "",
                    approved_changes,
                    false,
                    cx,
                    Self::toggle_approved_changes,
                ),
            ),
            Self::card_row(
                &crate::localization::text("connections.management.rollback_label"),
                Self::render_checkbox(
                    "cb-rollback",
                    "",
                    rollback,
                    false,
                    cx,
                    Self::toggle_rollback,
                ),
            ),
        ]);
        if iam_tls {
            safety_rows.push(
                div()
                    .px(px(s(12.0)))
                    .pb(px(s(6.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "connections.management.iam_tls_note",
                    ))
                    .into_any_element(),
            );
        }
        if let Some(note) = self.unknown_group_note() {
            safety_rows.push(
                div()
                    .px(px(s(12.0)))
                    .pb(px(s(6.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::warning())
                    .child(note)
                    .into_any_element(),
            );
        }
        for (flag, source) in self.inherited_safety() {
            safety_rows.push(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(s(12.0)))
                    .min_h(px(s(32.0)))
                    .px(px(s(12.0)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size()))
                            .text_color(Theme::text_dim())
                            .child(crate::localization::format(
                                "connections.management.inherited_safety",
                                &[("flag_label", &flag), ("source_name", &source)],
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(Theme::font_size()))
                            .text_color(Theme::text_dim())
                            .child(crate::localization::text(
                                "connections.management.enforced_label",
                            )),
                    )
                    .into_any_element(),
            );
        }

        let cluster_uri = crate::engine_form::uses_cluster_uri(self.database_type);
        #[cfg(not(target_arch = "wasm32"))]
        let server_control = if lance_engine {
            let browse_entity = cx.entity();
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                // min_w_0: a long path must scroll inside the field, not
                // widen the whole form past the dialog's right edge.
                .child(div().flex_1().min_w_0().child(server))
                .child(
                    // Normal height, level with the path field beside it.
                    Button::new("cm-lance-browse-directory")
                        .outline()
                        .label(crate::engine_form::lance_browse_button_label())
                        .on_click(move |_, window, app| {
                            browse_entity.update(app, |this, cx| {
                                this.handle_browse_lance_directory(window, cx);
                            });
                        }),
                )
                .into_any_element()
        } else if auth_mode == AuthMode::EntraBrowser
            && crate::engine_form::offers_azure_sql_servers(self.database_type)
        {
            self.render_azure_server_control(server, cx)
        } else {
            Self::field_control(server)
        };
        #[cfg(target_arch = "wasm32")]
        let server_control = if auth_mode == AuthMode::EntraBrowser
            && crate::engine_form::offers_azure_sql_servers(self.database_type)
        {
            self.render_azure_server_control(server, cx)
        } else {
            Self::field_control(server)
        };
        let mut server_rows: Vec<AnyElement> = vec![
            div()
                .px(px(s(12.0)))
                .pb(px(s(6.0)))
                .flex()
                .items_center()
                .gap(px(s(8.0)))
                .child(
                    Button::new("cm-paste-url")
                        .ghost()
                        .small()
                        .label(crate::localization::text(
                            "connections.management.paste_url_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.url_paste_open = !this.url_paste_open;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("cm-discover-cloud-profiles")
                        .ghost()
                        .small()
                        .label(crate::localization::text(
                            "warehouse.tree.discover_local_profiles",
                        ))
                        .on_click(cx.listener(|_this, _, _, cx| {
                            cx.emit(ConnectionManagementEvent::DiscoverCloudProfilesRequested);
                        })),
                )
                .into_any_element(),
        ];
        if self.url_paste_open {
            server_rows.push(Self::card_row(
                &crate::localization::text("connections.management.connection_string_label"),
                Self::field_control(Input::new(&self.url_paste_input).cleanable(true)),
            ));
        }
        let directory_label = if lance_engine {
            crate::engine_form::lance_directory_label(self.database_type)
                .expect("Lance engines have directory labels")
        } else {
            crate::localization::text(if file_engine {
                "connections.management.database_file_label"
            } else if self.database_type.is_dax() {
                "semantic_model.form.address_label"
            } else if cluster_uri {
                "connections.editor.cluster_uri_label"
            } else {
                "connections.management.host_label"
            })
        };
        server_rows.push(if lance_engine {
            Self::card_row_stacked(&directory_label, server_control)
        } else {
            Self::card_row(&directory_label, server_control)
        });
        if lance_engine {
            let note = |text: String| {
                div()
                    .px(px(s(12.0)))
                    .pb(px(s(6.0)))
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .whitespace_normal()
                    .child(text)
                    .into_any_element()
            };
            server_rows.push(note(crate::engine_form::lance_location_hint()));
            // A cloud location's sign-in section states its own read-only
            // mode; the local switch and note would misdescribe it. A folder
            // gets the Select-only switch here, since the Safety card is
            // hidden for Lance.
            if !lance_cloud {
                server_rows.push(Self::card_row(
                    &crate::engine_form::lance_read_only_label(),
                    Self::render_checkbox(
                        "cb-lance-read-only",
                        "",
                        self.block_select,
                        false,
                        cx,
                        Self::toggle_block_select,
                    ),
                ));
                server_rows.push(note(if self.block_select {
                    crate::engine_form::lance_read_only_note()
                } else {
                    crate::engine_form::lance_write_enabled_note()
                }));
                server_rows.push(Self::card_row(
                    &crate::localization::text("connections.management.approved_changes_label"),
                    Self::render_checkbox(
                        "cb-lance-approved-changes",
                        "",
                        self.approved_changes,
                        false,
                        cx,
                        Self::toggle_approved_changes,
                    ),
                ));
            }
        }
        if self.database_type.is_dax() && host_error.is_none() {
            server_rows.push(
                crate::semantic_model::form::render_address_hint(&self.server)
                    .px(px(s(12.0)))
                    .pb(px(s(6.0)))
                    .into_any_element(),
            );
        }
        if let Some(msg) = host_error {
            server_rows.push(
                div()
                    .px(px(s(12.0)))
                    .pb(px(s(6.0)))
                    .text_size(px(Theme::font_size()))
                    .text_color(Theme::error())
                    .child(msg)
                    .into_any_element(),
            );
        }
        if !lance_engine
            && !cluster_uri
            && !crate::engine_form::is_http_warehouse(self.database_type)
        {
            server_rows.push(Self::card_row(
                &crate::localization::text("connections.management.port_label"),
                div().w(px(s(90.0))).child(port).into_any_element(),
            ));
        }
        if !lance_engine {
            server_rows.push(Self::card_row(
                &crate::localization::text("connections.management.database_label"),
                database_control,
            ));
        }

        let mut advanced_rows = Vec::new();
        if !lance_engine {
            advanced_rows.push(Self::card_row(
                &crate::localization::text("connections.management.timeout_label"),
                div().w(px(s(90.0))).child(timeout).into_any_element(),
            ));
        }
        advanced_rows.push(Self::card_row(
            &crate::localization::text("connections.management.query_timeout_label"),
            div()
                .w(px(s(90.0)))
                .child(statement_timeout)
                .into_any_element(),
        ));
        if !lance_engine {
            advanced_rows.push(Self::card_row_stacked(
                &crate::localization::text("connections.management.startup_sql_label"),
                startup_sql.into_any_element(),
            ));
        }
        advanced_rows.push(Self::card_row_stacked(
            &crate::localization::text("connections.management.notes_label"),
            notes.into_any_element(),
        ));

        let form_body = div()
            .id("cm_form_scroll")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .p(px(s(16.0)))
            .flex()
            .flex_col()
            .gap(px(s(16.0)))
            .child(Self::group(
                &crate::localization::text("connections.management.organization_section"),
                vec![
                    Self::card_row(
                        &crate::localization::text("connections.management.name_label"),
                        Self::field_control(name),
                    ),
                    Self::card_row(
                        &crate::localization::text("connections.management.database_engine_label"),
                        Self::field_control(
                            div().flex().flex_col().gap(px(s(2.0))).child(engine).when(
                                self.engine_auto_detect,
                                |d| {
                                    d.child(
                                        div()
                                            .text_size(px(Theme::font_size()))
                                            .text_color(Theme::text_dim())
                                            .child(crate::engine_form::auto_detect_hint(
                                                self.database_type,
                                            )),
                                    )
                                },
                            ),
                        ),
                    ),
                    Self::card_row(
                        &crate::localization::text("connections.management.client_label"),
                        client_select,
                    ),
                    Self::card_row(
                        &crate::localization::text("connections.management.project_label"),
                        project_select,
                    ),
                    Self::card_row_stacked(
                        &crate::localization::text("connections.management.environment_label"),
                        env_segmented,
                    ),
                ],
            ))
            .child(Self::group(
                &crate::localization::text("connections.management.server_section"),
                server_rows,
            ))
            .when(lance_cloud, |body| {
                body.child(Self::group(
                    &crate::localization::text("lance.cloud_form.management_section"),
                    vec![
                        div()
                            .px(px(s(12.0)))
                            .py(px(s(8.0)))
                            .child(self.lance_cloud.clone())
                            .into_any_element(),
                    ],
                ))
            })
            .when(!lance_engine && !oracle_external, |body| {
                body.child(Self::group(
                    &crate::localization::text("connections.management.authentication_section"),
                    auth_rows,
                ))
            })
            .when(self.database_type == DatabaseType::Oracle, |body| {
                body.child(Self::group(
                    &crate::localization::text("connections.management.oracle_section"),
                    vec![
                        div()
                            .px(px(s(12.0)))
                            .py(px(s(8.0)))
                            .child(self.oracle_form.clone())
                            .into_any_element(),
                    ],
                ))
            })
            .when(!lance_engine, |body| {
                body.child(Self::group(
                    &crate::localization::text("connections.management.safety_section"),
                    safety_rows,
                ))
            })
            .when_some(health_message, |body, health| {
                body.child(Self::group(
                    &crate::localization::text("connections.management.health_section"),
                    vec![Self::card_row_stacked(
                        &crate::localization::text(
                            "connections.management.last_observed_status_label",
                        ),
                        div()
                            .text_size(px(Theme::font_size()))
                            .text_color(Theme::text_dim())
                            .child(health)
                            .into_any_element(),
                    )],
                ))
            })
            .child(Self::group(
                &crate::localization::text("connections.management.advanced_section"),
                advanced_rows,
            ))
            .when(!errors.is_empty(), |st| {
                st.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(s(2.0)))
                        .children(errors.iter().map(|e| {
                            div()
                                .text_size(px(Theme::font_size()))
                                .text_color(Theme::error())
                                .child(e.clone())
                        })),
                )
            })
            .when_some(test_result, |st, result| {
                st.child(
                    div()
                        .text_size(px(Theme::font_size()))
                        .text_color(if test_success {
                            Theme::success()
                        } else {
                            Theme::error()
                        })
                        .child(result),
                )
            });

        // ----- Button bar -----
        // Wraps onto a second line on a narrow dialog instead of pushing
        // Save and Close past its right edge.
        let button_bar = div()
            .debug_selector(|| "cm-footer".to_string())
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(s(8.0)))
            .p(px(s(12.0)))
            .border_t_1()
            .border_color(Theme::border())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(Self::footer_button(
                        FooterAction::Test,
                        crate::localization::text("connections.management.test_button"),
                        can_save && !lance_testing,
                        cx,
                        Self::handle_test,
                    ))
                    .child(Self::footer_button(
                        FooterAction::TestAll,
                        crate::localization::text("connections.management.test_all_button"),
                        !self.testing_all,
                        cx,
                        Self::handle_test_all,
                    ))
                    .child(Self::footer_button(
                        FooterAction::Favorite,
                        crate::localization::text(
                            if self
                                .editing_id
                                .and_then(|id| ConnectionStore::global().get(id))
                                .is_some_and(|profile| profile.favorite)
                            {
                                "connections.management.unfavorite_button"
                            } else {
                                "connections.management.favorite_button"
                            },
                        ),
                        self.editing_id.is_some(),
                        cx,
                        Self::handle_toggle_favorite,
                    )),
            )
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap(px(s(8.0)))
                    .child(
                        div()
                            .min_w_0()
                            .text_size(px(Theme::font_size()))
                            .text_color(Theme::text_dim())
                            .child(status_message),
                    )
                    .child(Self::footer_button(
                        FooterAction::Connect,
                        crate::localization::text("connections.management.connect_button"),
                        can_save,
                        cx,
                        Self::handle_connect,
                    ))
                    .child(Self::footer_button(
                        FooterAction::Save,
                        crate::localization::text("connections.management.save_button"),
                        can_save,
                        cx,
                        Self::handle_save,
                    ))
                    .child(Self::footer_button(
                        FooterAction::Close,
                        crate::localization::text("connections.management.close_button"),
                        true,
                        cx,
                        Self::handle_close,
                    )),
            );

        // `min_w_0` on this pane and the row holding it: without it a flex
        // item can't get narrower than its widest unwrapped text (a long
        // hint), so the form and its footer ran past the dialog's right edge.
        let right_pane = div()
            .debug_selector(|| "cm-form-pane".to_string())
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            // Without min_w_0 the pane grows to its widest line (a Lance
            // location hint, a long path) and pushes the form's right column
            // and the Save / Close buttons past the dialog edge.
            .min_w_0()
            .flex()
            .flex_col()
            .child(form_body)
            .child(button_bar);

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_row()
            .child(left_pane)
            .child(split_divider)
            .child(right_pane)
            .into_any_element()
    }
}

/// The saved profile a tree row stands for. A profile leaf names its own; a
/// server or database row names the one connection filed beneath it, so a
/// click on `help` or `Samples` opens the `help` connection rather than only
/// expanding the row. A row holding several connections (or a client,
/// project or environment row) names none.
pub(super) fn profile_for_node(tree: &ConnectionManagementTree, id: &str) -> Option<Uuid> {
    let node = tree.nodes.iter().find(|n| n.id.0 == id)?;
    if node.profile_id.is_some() {
        return node.profile_id;
    }
    if !matches!(
        node.kind,
        ConnectionManagementNodeKind::SqlServer | ConnectionManagementNodeKind::SqlDatabase
    ) {
        return None;
    }
    let mut found = None;
    let mut stack = vec![node.id.clone()];
    while let Some(parent) = stack.pop() {
        for child in tree.children_of(Some(&parent)) {
            if child.kind == ConnectionManagementNodeKind::SavedProfile {
                if found.is_some() {
                    return None;
                }
                found = child.profile_id;
            }
            stack.push(child.id.clone());
        }
    }
    found
}

fn localize_tree_labels(tree: &mut ConnectionManagementTree) {
    for node in &mut tree.nodes {
        if node.kind == ConnectionManagementNodeKind::KustoRoot {
            node.label = crate::localization::text("connections.management.kusto_root");
            continue;
        }
        if node.kind == ConnectionManagementNodeKind::FileDatabasesRoot {
            node.label = crate::localization::text("connections.management.files_root");
            continue;
        }
        if node.kind == ConnectionManagementNodeKind::SemanticModelRoot {
            node.label = crate::localization::text("connections.management.semantic_model_root");
            continue;
        }
        // Anything else is a name of the user's own: a folder or a client may
        // be called "TEST".
        use ConnectionManagementNodeKind as Kind;
        let key = match (node.kind, node.label.as_str()) {
            (Kind::SqlServersRoot, "SQL Servers") => "connections.management.sql_servers_root",
            (Kind::Client, "Unassigned Client") => "connections.management.unassigned_client",
            (Kind::Project, "Unassigned Project") => "connections.management.unassigned_project",
            (Kind::Environment, "PRODUCTION") => "connections.management.production_environment",
            (Kind::Environment, "STAGING") => "connections.management.staging_environment",
            (Kind::Environment, "TEST") => "connections.management.test_environment",
            (Kind::Environment, "DEV") => "connections.management.dev_environment",
            (Kind::Environment, "LOCAL") => "connections.management.local_environment",
            (Kind::Environment, "UNSET") => "connections.management.unset_environment",
            _ => continue,
        };
        node.label = crate::localization::text(key);
    }
}

pub(super) fn connection_tree_content_width(plans: &[RowPlan]) -> f32 {
    plans
        .iter()
        .map(|plan| {
            let label = plan.label.chars().count() as f32 * 7.0;
            let badges = plan
                .badges
                .iter()
                .map(|badge| badge.chars().count() as f32 * 6.0 + 12.0)
                .sum::<f32>();
            plan.depth as f32 * TREE_LEVEL_INDENT + DISCLOSURE_ICON_SIZE + 28.0 + label + badges
        })
        .fold(0.0, f32::max)
}

/// Badge shown on a saved-profile row whose profile routes through a relay
/// device rather than connecting straight to `server:port`.
pub(super) const RELAY_BADGE: &str = "via relay";

/// Appends the [`RELAY_BADGE`] to every saved-profile node whose profile uses a
/// [`ConnectionRoute::ViaRelay`](sqlly_core::ConnectionRoute) route. The tree
/// (built in `sqlly-core`) has no notion of routing, so the badge is stamped
/// here from the profiles that seeded it. Node ids for saved profiles are
/// `profile:{uuid}`, matching how the tree builder labels them.
fn tag_relay_routes(tree: &mut ConnectionManagementTree, profiles: &[ConnectionProfile]) {
    use sqlly_core::connection::ConnectionRoute;
    let relay_node_ids: HashSet<String> = profiles
        .iter()
        .filter(|p| matches!(p.route, ConnectionRoute::ViaRelay { .. }))
        .map(|p| format!("profile:{}", p.id.0))
        .collect();
    for node in tree.nodes.iter_mut() {
        if node.kind == ConnectionManagementNodeKind::SavedProfile
            && relay_node_ids.contains(&node.id.0)
            && !node.badges.iter().any(|b| b == RELAY_BADGE)
        {
            node.badges.push(RELAY_BADGE.to_string());
        }
    }
}

fn connection_health_badge(profile: &ConnectionProfile) -> &'static str {
    match profile.status.last_test_status {
        Some(ConnectionTestStatus::Succeeded) => "healthy",
        Some(ConnectionTestStatus::Failed) => "failed",
        Some(ConnectionTestStatus::Untested) | None => "untested",
    }
}

fn tag_connection_health(tree: &mut ConnectionManagementTree, profiles: &[ConnectionProfile]) {
    let health_by_node: std::collections::HashMap<String, &'static str> = profiles
        .iter()
        .map(|profile| {
            (
                format!("profile:{}", profile.id.0),
                connection_health_badge(profile),
            )
        })
        .collect();
    for node in &mut tree.nodes {
        if node.kind == ConnectionManagementNodeKind::SavedProfile
            && let Some(badge) = health_by_node.get(&node.id.0)
            && !node.badges.iter().any(|existing| existing == badge)
        {
            node.badges.push((*badge).to_string());
        }
    }
}

pub(super) fn connection_health_description(
    profile: &ConnectionProfile,
    now: chrono::DateTime<chrono::Utc>,
) -> String {
    let status = crate::localization::text(match connection_health_badge(profile) {
        "healthy" => "connections.management.healthy_badge",
        "failed" => "connections.management.failed_badge",
        _ => "connections.management.untested_badge",
    });
    let observed = profile
        .status
        .last_tested_at
        .map(|at| relative_health_age(now.signed_duration_since(at)))
        .unwrap_or_else(|| crate::localization::text("connections.management.never_tested"));
    if let Some(error) = crate::connection_health::last_error_text(&profile.status) {
        crate::localization::format(
            "connections.management.health_with_error",
            &[
                ("status", &status),
                ("observed", &observed),
                ("error", &error.to_string()),
            ],
        )
    } else {
        crate::localization::format(
            "connections.management.health_without_error",
            &[("status", &status), ("observed", &observed)],
        )
    }
}

pub(super) fn relative_health_age(age: chrono::Duration) -> String {
    let seconds = age.num_seconds().max(0);
    let (key, count) = if seconds < 60 {
        ("connections.management.health_just_now", 0)
    } else if seconds < 3_600 {
        ("connections.management.health_minutes_ago", seconds / 60)
    } else if seconds < 86_400 {
        ("connections.management.health_hours_ago", seconds / 3_600)
    } else {
        ("connections.management.health_days_ago", seconds / 86_400)
    };
    if count == 0 {
        crate::localization::text(key)
    } else {
        crate::localization::format(key, &[("count", &count.to_string())])
    }
}

/// Recursive walk producing owned row plans. Kept as a free function so the
/// immutable `ConnectionManagementTree` borrow stays self-contained and does
/// not conflict with the mutable `cx.listener` row construction in `render`.
fn walk(
    tree: &ConnectionManagementTree,
    expanded: &HashSet<String>,
    parent: Option<&sqlly_core::ConnectionManagementNodeId>,
    depth: usize,
    parent_ids: &HashSet<String>,
    out: &mut Vec<RowPlan>,
) {
    for node in tree.children_of(parent) {
        let has_children = parent_ids.contains(&node.id.0);
        out.push(RowPlan {
            id: node.id.0.clone(),
            label: node.label.clone(),
            depth,
            has_children,
            badges: node.badges.clone(),
        });
        if has_children && expanded.contains(&node.id.0) {
            walk(tree, expanded, Some(&node.id), depth + 1, parent_ids, out);
        }
    }
}
