use super::lance_cloud_model::SecretMode;
use super::*;

impl ConnectionManagement {
    /// Load a profile into the form fields for editing.
    pub(super) fn load_profile(
        &mut self,
        profile: ConnectionProfile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.form_loads += 1;
        self.editing_id = Some(profile.id.0);
        self.editing_edit = ConnectionStore::global().edit_count(profile.id.0);
        self.duplicate_of = None;
        self.lance_cloud
            .update(cx, |form, cx| form.load(&profile, window, cx));
        self.warehouse_form
            .update(cx, |form, cx| form.load(&profile, window, cx));
        self.kusto_form
            .update(cx, |form, cx| form.load(&profile, cx));
        self.oracle_form.update(cx, |form, cx| {
            form.fill(
                profile.database_type,
                profile.oracle_options.as_ref(),
                window,
                cx,
            )
        });
        self.environment = profile.environment;
        self.database_type = profile.database_type;
        self.apply_engine_field_placeholders(profile.database_type, window, cx);
        self.engine_auto_detect =
            profile.engine_auto_detect && profile.database_type.is_command_engine();
        self.encrypt = profile.encrypt;
        self.trust = profile.trust_server_certificate;
        // The form always holds a resolved mode; a `Legacy` profile shows the
        // mode its booleans have always meant.
        self.tls_mode = profile.effective_tls_mode();
        self.pasted_tls_direct = None;
        self.tls_ca_file = profile
            .tls_ca_file
            .as_deref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        self.tls_client_cert_file = profile
            .tls_client_cert_file
            .as_deref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        self.tls_client_key_file = profile
            .tls_client_key_file
            .as_deref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();
        self.sync_tls_inputs(window, cx);
        self.block_select = profile.block_all_but_select;
        self.approved_changes = profile.require_approved_changes;
        self.rollback = profile.auto_wrap_rollback;
        self.host_validation = if crate::engine_form::is_file_engine(profile.database_type) {
            HostValidationResult::Valid
        } else {
            crate::connection_editor::validate_server_text(profile.database_type, &profile.server)
        };
        self.entra_account = profile.entra_account.clone();
        self.dirty = false;
        self.close_confirm = false;
        self.database_dropdown_open = false;
        self.database_list = None;
        self.database_list_error = None;

        self.auth_mode = match &profile.authentication {
            _ if crate::engine_form::is_warehouse(profile.database_type) => AuthMode::Warehouse,
            AuthenticationType::Warehouse(auth) if auth.azure_identity().is_some() => {
                AuthMode::AzureIdentity
            }
            // A warehouse sign-in on another engine cannot be used; the form
            // asks for that engine's own.
            AuthenticationType::Warehouse(_) => AuthMode::default_for(profile.database_type),
            AuthenticationType::SqlLogin { .. } => AuthMode::SqlLogin,
            AuthenticationType::Integrated => AuthMode::Integrated,
            AuthenticationType::EntraBrowser => AuthMode::EntraBrowser,
            AuthenticationType::EntraDeviceCode => AuthMode::EntraBrowser,
            AuthenticationType::AwsRdsIam { .. } => AuthMode::AwsRdsIam,
            AuthenticationType::GcpCloudSqlIam { .. } => AuthMode::GcpCloudSqlIam,
            AuthenticationType::AuthToken { .. } => AuthMode::AuthToken,
            AuthenticationType::PostgresOAuth {
                flow: sqlly_core::PgOAuthFlow::DeviceCode,
                ..
            } => AuthMode::PgOAuth,
            AuthenticationType::PostgresOAuth {
                flow: sqlly_core::PgOAuthFlow::BearerToken,
                ..
            } => AuthMode::PgOAuthToken,
        };
        if self.auth_mode == AuthMode::EntraBrowser && self.entra_account.is_none() {
            self.reload_entra_accounts();
            self.entra_account = sole_entra_binding(&self.entra_accounts);
        }
        self.apply_iam_auth_mode_side_effects(self.auth_mode, window, cx);

        self.name = profile.name;
        self.server = profile.server;
        self.port = profile.port.to_string();
        let engine_label =
            crate::engine_form::picker_label(self.database_type, self.engine_auto_detect);
        self.engine_committed.set(engine_label.clone());
        self.engine_select.update(cx, |state, cx| {
            state.set_selected_value(&engine_label, window, cx)
        });
        self.database = profile.database.unwrap_or_default();
        self.client = profile.client.unwrap_or_default();
        self.project = profile.project.unwrap_or_default();
        self.opened_groups = (self.client.clone(), self.project.clone());
        self.timeout = profile.timeout_seconds.to_string();
        self.statement_timeout = profile
            .statement_timeout_seconds
            .map(|s| s.to_string())
            .unwrap_or_default();
        self.startup_sql = profile.startup_sql.clone().unwrap_or_default();
        self.notes = profile.notes.clone().unwrap_or_default();

        match &profile.authentication {
            AuthenticationType::SqlLogin {
                username,
                secret_ref,
            } => {
                self.username = username.clone();
                self.connection_sql_account =
                    if secret_ref.provider == SecretProvider::MacOsKeychain {
                        // A reference with nothing behind it opens as an
                        // empty field, as in the connection editor.
                        Uuid::parse_str(&secret_ref.key).ok().filter(|id| {
                            !matches!(crate::sql_credentials::load_password(*id), Ok(None))
                        })
                    } else {
                        None
                    };
                if secret_ref.provider == SecretProvider::InMemory {
                    let key = secret_ref.key.clone();
                    self.password
                        .update(cx, |f, cx| f.set_value(key, window, cx));
                } else if self.connection_sql_account.is_some() {
                    // The real password is in the keychain and never comes back
                    // here; the field shows a fixed-length stand-in so the row
                    // does not read as "no password saved".
                    self.password.update(cx, |f, cx| {
                        f.set_value(crate::connection_editor::password_mask(), window, cx)
                    });
                } else {
                    self.password
                        .update(cx, |f, cx| f.set_value("", window, cx));
                }
            }
            AuthenticationType::AwsRdsIam {
                username,
                region,
                profile: aws_profile,
            } => {
                self.username = username.clone();
                self.aws_region = region.clone();
                self.aws_profile = aws_profile.clone().unwrap_or_default();
                self.password
                    .update(cx, |f, cx| f.set_value("", window, cx));
            }
            AuthenticationType::GcpCloudSqlIam { username } => {
                self.username = username.clone();
                self.password
                    .update(cx, |f, cx| f.set_value("", window, cx));
            }
            // A libSQL token is shown like a password: its value when it is
            // in memory, a stand-in when it lives in the keychain (the entry
            // id is kept so an untouched field re-saves the same reference).
            AuthenticationType::AuthToken { secret_ref } => {
                self.username.clear();
                self.connection_sql_account =
                    if secret_ref.provider == SecretProvider::MacOsKeychain {
                        Uuid::parse_str(&secret_ref.key).ok()
                    } else {
                        None
                    };
                let shown = if secret_ref.provider == SecretProvider::InMemory {
                    secret_ref.key.clone()
                } else if self.connection_sql_account.is_some() {
                    crate::connection_editor::password_mask()
                } else {
                    String::new()
                };
                self.password
                    .update(cx, |f, cx| f.set_value(shown, window, cx));
            }
            // PostgreSQL OAuth keeps its client secret / bearer token like a
            // libSQL token.
            AuthenticationType::PostgresOAuth {
                username,
                issuer,
                client_id,
                scope,
                secret_ref,
                ..
            } => {
                self.username = username.clone();
                self.pg_oauth_issuer = issuer.clone();
                self.pg_oauth_client_id = client_id.clone();
                self.pg_oauth_scope = scope.clone();
                self.connection_sql_account =
                    if secret_ref.provider == SecretProvider::MacOsKeychain {
                        Uuid::parse_str(&secret_ref.key).ok()
                    } else {
                        None
                    };
                let shown = if secret_ref.provider == SecretProvider::InMemory {
                    secret_ref.key.clone()
                } else if self.connection_sql_account.is_some() {
                    crate::connection_editor::password_mask()
                } else {
                    String::new()
                };
                self.password
                    .update(cx, |f, cx| f.set_value(shown, window, cx));
            }
            _ => {
                self.username.clear();
                self.password
                    .update(cx, |f, cx| f.set_value("", window, cx));
            }
        }

        // Push the loaded values into the input / select states.
        let name = self.name.clone();
        self.name_input
            .update(cx, |s, cx| s.set_value(name, window, cx));
        let server = self.server.clone();
        self.server_input
            .update(cx, |s, cx| s.set_value(server, window, cx));
        let port = self.port.clone();
        self.port_input
            .update(cx, |s, cx| s.set_value(port, window, cx));
        let database = self.database.clone();
        self.database_input
            .update(cx, |s, cx| s.set_value(database, window, cx));
        let username = self.username.clone();
        self.username_input
            .update(cx, |s, cx| s.set_value(username, window, cx));
        let aws_region = self.aws_region.clone();
        self.aws_region_input
            .update(cx, |s, cx| s.set_value(aws_region, window, cx));
        for (input, value) in [
            (&self.pg_oauth_issuer_input, self.pg_oauth_issuer.clone()),
            (
                &self.pg_oauth_client_id_input,
                self.pg_oauth_client_id.clone(),
            ),
            (&self.pg_oauth_scope_input, self.pg_oauth_scope.clone()),
        ] {
            input.update(cx, |s, cx| s.set_value(value, window, cx));
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.aws_profile_select_stale = true;
        }
        let timeout = self.timeout.clone();
        self.timeout_input
            .update(cx, |s, cx| s.set_value(timeout, window, cx));
        let statement_timeout = self.statement_timeout.clone();
        self.statement_timeout_input
            .update(cx, |s, cx| s.set_value(statement_timeout, window, cx));
        let startup_sql = self.startup_sql.clone();
        self.startup_sql_input
            .update(cx, |s, cx| s.set_value(startup_sql, window, cx));
        let notes = self.notes.clone();
        self.notes_input
            .update(cx, |s, cx| s.set_value(notes, window, cx));
        self.sync_entity_selects(window, cx);
        if self.database_type.is_lance() {
            // A saved Lance connection keeps its read-only / writes choice.
            self.apply_lance_defaults(true, window, cx);
        }

        self.test_result = None;
        self.status_message = crate::localization::format(
            "connections.management.editing_profile",
            &[("profile_name", &self.name)],
        );
    }

    /// Reset the form to a blank "new connection" state.
    pub(super) fn add_server(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.form_loads += 1;
        self.editing_id = None;
        self.duplicate_of = None;
        self.environment = ConnectionEnvironment::Local;
        self.auth_mode = AuthMode::SqlLogin;
        self.encrypt = true;
        self.trust = false;
        self.tls_mode = TlsMode::VerifyFull;
        self.pasted_tls_direct = None;
        self.tls_ca_file = String::new();
        self.tls_client_cert_file = String::new();
        self.tls_client_key_file = String::new();
        self.sync_tls_inputs(window, cx);
        self.block_select = false;
        self.approved_changes = false;
        self.rollback = false;
        self.selected = None;
        self.test_result = None;
        self.host_validation = HostValidationResult::Empty;
        self.entra_account = None;
        self.connection_sql_account = None;
        self.dirty = false;
        self.close_confirm = false;
        self.database_dropdown_open = false;
        self.database_list = None;
        self.database_list_error = None;
        self.status_message =
            crate::localization::text("connections.management.add_connection_status");

        self.name.clear();
        self.server.clear();
        self.lance_cloud.update(cx, |form, cx| {
            form.set_location("", cx);
            form.reset(window, cx);
        });
        self.warehouse_form.update(cx, |form, cx| {
            form.set_engine(DatabaseType::SqlServer, window, cx);
        });
        self.kusto_form.update(cx, |form, cx| {
            form.set_engine(DatabaseType::SqlServer, cx);
        });
        self.oracle_form.update(cx, |form, cx| {
            form.set_engine(DatabaseType::SqlServer, window, cx);
        });
        self.port = "1433".to_string();
        self.database_type = DatabaseType::SqlServer;
        self.apply_engine_field_placeholders(DatabaseType::SqlServer, window, cx);
        self.engine_auto_detect = false;
        self.database.clear();
        self.username.clear();
        self.aws_region.clear();
        self.aws_profile.clear();
        self.pg_oauth_issuer.clear();
        self.pg_oauth_client_id.clear();
        self.pg_oauth_scope.clear();
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.gcp_adc_status.clear();
            self.aws_profile_select_stale = true;
        }
        self.password
            .update(cx, |f, cx| f.set_value("", window, cx));
        self.client.clear();
        self.project.clear();
        self.timeout = "30".to_string();
        self.statement_timeout = String::new();
        self.startup_sql = String::new();
        self.notes = String::new();
        self.name_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.server_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.port_input
            .update(cx, |s, cx| s.set_value("1433", window, cx));
        self.engine_committed
            .set(DatabaseType::SqlServer.display_name());
        self.engine_select.update(cx, |state, cx| {
            state.set_selected_value(
                &DatabaseType::SqlServer.display_name().to_string(),
                window,
                cx,
            )
        });
        self.database_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.username_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.aws_region_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        for input in [
            &self.pg_oauth_issuer_input,
            &self.pg_oauth_client_id_input,
            &self.pg_oauth_scope_input,
        ] {
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }
        self.timeout_input
            .update(cx, |s, cx| s.set_value("30", window, cx));
        self.statement_timeout_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.startup_sql_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.notes_input
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.sync_entity_selects(window, cx);
        cx.notify();
    }

    /// Switches the Notes placeholder between the server and Lance wording
    /// when the engine changes (picked, detected or loaded from a profile).
    pub(super) fn sync_notes_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A Lance engine's server field is a folder, not a host name.
        if self.server_placeholder_engine.get() != Some(self.database_type) {
            self.server_placeholder_engine.set(Some(self.database_type));
            let server = match self.database_type {
                DatabaseType::Lance => "/path/to/dataset.lance",
                DatabaseType::LanceDb => "/path/to/lancedb",
                _ => "server.example.com",
            };
            self.server_input
                .update(cx, |state, cx| state.set_placeholder(server, window, cx));
        }
        let lance = self.database_type.is_lance();
        if self.notes_placeholder_lance.get() == lance {
            return;
        }
        self.notes_placeholder_lance.set(lance);
        let value = crate::engine_form::notes_placeholder_text(lance, true);
        self.notes_input
            .update(cx, |state, cx| state.set_placeholder(value, window, cx));
    }

    pub(super) fn set_environment(&mut self, env: ConnectionEnvironment, cx: &mut Context<Self>) {
        self.environment = env;
        self.mark_dirty();
        // Mirror the Swift safety defaults: Production/Staging force the
        // rollback safety net on; Production also forces SELECT-only.
        if matches!(
            env,
            ConnectionEnvironment::Production | ConnectionEnvironment::Staging
        ) {
            self.rollback = true;
        }
        if env == ConnectionEnvironment::Production {
            self.block_select = true;
        }
        if self.test_result.is_some() {
            self.test_result = None;
        }
        cx.notify();
    }

    /// The PostgreSQL OAuth sign-in the form describes.
    fn pg_oauth_authentication(
        &self,
        username: String,
        secret_ref: SecretRef,
    ) -> AuthenticationType {
        AuthenticationType::PostgresOAuth {
            username,
            issuer: self.pg_oauth_issuer.trim().to_string(),
            client_id: self.pg_oauth_client_id.trim().to_string(),
            scope: self.pg_oauth_scope.trim().to_string(),
            flow: if self.auth_mode == AuthMode::PgOAuthToken {
                sqlly_core::PgOAuthFlow::BearerToken
            } else {
                sqlly_core::PgOAuthFlow::DeviceCode
            },
            secret_ref,
        }
    }

    pub(super) fn set_auth_mode(
        &mut self,
        mode: AuthMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // The password field means a client secret or a bearer token in the
        // OAuth modes; never carry a secret across into a different meaning.
        let oauth = |m: AuthMode| matches!(m, AuthMode::PgOAuth | AuthMode::PgOAuthToken);
        if mode != self.auth_mode && (oauth(mode) || oauth(self.auth_mode)) {
            self.connection_sql_account = None;
            self.password
                .update(cx, |f, cx| f.set_value("", window, cx));
        }
        self.auth_mode = mode;
        self.mark_dirty();
        self.apply_iam_auth_mode_side_effects(mode, window, cx);
        if mode == AuthMode::EntraBrowser {
            self.reload_entra_accounts();
            if self.entra_accounts.len() == 1 {
                self.entra_account = sole_entra_binding(&self.entra_accounts);
            }
            // Best-effort discovery: populate the picker but don't open the
            // dropdown or gate manual entry on it.
            self.azure_servers_loading = true;
            self.azure_servers_error = None;
            self.azure_server_dropdown_open = false;
            self.azure_server_help_copied = false;
            cx.emit(ConnectionManagementEvent::RefreshAzureServersRequested);
        } else {
            self.azure_server_dropdown_open = false;
        }
        if self.test_result.is_some() {
            self.test_result = None;
        }
        cx.notify();
    }

    /// Build a validation snapshot from the current form state.
    pub(super) fn build_form(&self, cx: &mut Context<Self>) -> ConnectionOptionsForm {
        let name = self.name.trim().to_string();
        let server = self.server.trim().to_string();
        let port: u16 = if crate::engine_form::is_file_engine(self.database_type) {
            1
        } else {
            self.port.trim().parse().unwrap_or(0)
        };
        let database = if self.database_type.is_lance() {
            Some("main".to_string())
        } else {
            let d = self.database.trim().to_string();
            if d.is_empty() { None } else { Some(d) }
        };
        let client = {
            let c = self.client.trim().to_string();
            if c.is_empty() { None } else { Some(c) }
        };
        let project = {
            let p = self.project.trim().to_string();
            if p.is_empty() { None } else { Some(p) }
        };
        let timeout: u64 = self.timeout.trim().parse().unwrap_or(0);
        let username = if self.database_type.is_lance() {
            String::new()
        } else {
            self.username.trim().to_string()
        };
        let password = if self.database_type.is_lance() {
            String::new()
        } else {
            self.password.read(cx).value().to_string()
        };

        let authentication = match self.auth_mode {
            AuthMode::SqlLogin => AuthenticationType::SqlLogin {
                username,
                secret_ref: SecretRef {
                    provider: if self.connection_sql_account.is_some() {
                        SecretProvider::MacOsKeychain
                    } else {
                        SecretProvider::InMemory
                    },
                    key: self
                        .connection_sql_account
                        .map(|id| id.to_string())
                        .unwrap_or(password),
                },
            },
            AuthMode::Integrated => AuthenticationType::Integrated,
            AuthMode::EntraBrowser => AuthenticationType::EntraBrowser,
            AuthMode::AwsRdsIam => AuthenticationType::AwsRdsIam {
                username,
                region: self.aws_region.trim().to_string(),
                profile: {
                    let profile = self.aws_profile.trim();
                    if profile.is_empty() {
                        None
                    } else {
                        Some(profile.to_string())
                    }
                },
            },
            AuthMode::GcpCloudSqlIam => AuthenticationType::GcpCloudSqlIam { username },
            AuthMode::AuthToken => AuthenticationType::AuthToken {
                secret_ref: SecretRef {
                    provider: SecretProvider::InMemory,
                    key: password.trim().to_string(),
                },
            },
            AuthMode::PgOAuth | AuthMode::PgOAuthToken => self.pg_oauth_authentication(
                username,
                SecretRef {
                    provider: SecretProvider::InMemory,
                    key: password.trim().to_string(),
                },
            ),
            // Checked by their own sections when the profile is built.
            AuthMode::Warehouse | AuthMode::AzureIdentity => AuthenticationType::AuthToken {
                secret_ref: SecretRef::empty_in_memory(),
            },
        };

        let mode = if self.editing_id.is_some() {
            ConnectionOptionsFormMode::EditSaved
        } else {
            ConnectionOptionsFormMode::CreateManual
        };

        ConnectionOptionsForm {
            mode,
            name,
            server,
            port,
            database,
            environment: self.environment,
            client,
            project,
            authentication,
            encrypt: self.encrypt && !self.database_type.is_lance(),
            trust_server_certificate: self.trust && !self.database_type.is_lance(),
            timeout_seconds: timeout,
            application_name: "SQLLY".to_string(),
            auto_wrap_rollback: self.rollback && !self.database_type.is_lance(),
            block_all_but_select: self.block_select,
            require_approved_changes: self.approved_changes,
            validation_errors: Vec::new(),
        }
    }

    pub(super) fn validation_errors(&self, cx: &mut Context<Self>) -> Vec<String> {
        let mut errors: Vec<String> = self
            .build_form(cx)
            .validate()
            .into_iter()
            .map(|error| {
                crate::localization::text(match error.field.as_str() {
                    "name" => "connections.management.validation_name_required",
                    "server" => "connections.management.validation_server_required",
                    "port" => "connections.management.validation_port_required",
                    "timeout_seconds" => "connections.management.validation_timeout_required",
                    _ => return error.message,
                })
            })
            .collect();
        if self.database_type.is_lance()
            && !self.name.trim().is_empty()
            && !self.server.trim().is_empty()
        {
            // The cloud section's own, localized messages come first; the
            // profile-shape check only reports what they do not cover.
            let cloud = self.lance_cloud.read(cx);
            let cloud_issues = cloud.issues(false);
            if !cloud_issues.is_empty() {
                errors.extend(cloud_issues);
            } else if let Err(error) = lance_profile_shape(
                self.name.trim(),
                self.server.trim(),
                self.database_type,
                cloud.remote_config(SecretMode::Save),
            ) {
                errors.push(error);
            }
        }
        errors
    }

    /// The Lance profile the form describes. Cloud settings come from the
    /// sign-in section: `Save` references secrets by keychain id (written
    /// by [`Self::store_lance_secrets`] before the profile is stored),
    /// `Test` carries typed secrets in memory for a throwaway test profile.
    pub(super) fn build_lance_profile(
        &self,
        mode: SecretMode,
        cx: &mut Context<Self>,
    ) -> Result<ConnectionProfile, String> {
        let cloud = self.lance_cloud.read(cx);
        let mut profile = lance_profile_shape(
            self.name.trim(),
            self.server.trim(),
            self.database_type,
            cloud.remote_config(mode),
        )?;
        cloud.apply_tls(&mut profile);
        let opt = |value: &str| {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_string())
        };
        let timeout = self.timeout.trim().parse::<u64>().unwrap_or(30);
        profile.environment = self.environment;
        profile.client = opt(&self.client);
        profile.project = opt(&self.project);
        profile.timeout_seconds = if timeout == 0 { 30 } else { timeout };
        profile.statement_timeout_seconds = self
            .statement_timeout
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|seconds| *seconds > 0);
        profile.notes = opt(&self.notes);
        // Cloud locations are read-only whatever the local toggle says.
        profile.block_all_but_select = self.block_select || profile.is_lance_remote();
        profile.require_approved_changes = self.approved_changes;
        // Clearing Select-only is a local profile's explicit write opt-in;
        // the constructor's runtime read-only request follows that choice.
        profile.enforce_read_only = profile.block_all_but_select;
        if let Some(id) = self.editing_id {
            profile.id.0 = id;
            if let Some(existing) = ConnectionStore::global().get(id) {
                carry_unexposed_fields(&mut profile, &existing);
            }
        } else if let Some(pending) = &self.duplicate_of {
            profile.id = pending.copy.profile.id;
            carry_unexposed_fields(&mut profile, &pending.copy.profile);
        }
        let errors = profile.validate_lance();
        if errors.is_empty() {
            Ok(profile)
        } else {
            Err(errors.join("; "))
        }
    }

    /// Build a full connection profile from the form. Caller should ensure
    /// validation has passed first.
    pub(super) fn build_profile(
        &self,
        cx: &mut Context<Self>,
    ) -> Result<ConnectionProfile, String> {
        if self.database_type.is_lance() {
            return self.build_lance_profile(SecretMode::Save, cx);
        }
        let name = self.name.trim().to_string();
        let server = self.server.trim().to_string();
        let port: u16 = if crate::engine_form::is_file_engine(self.database_type) {
            0
        } else {
            self.port.trim().parse().unwrap_or(0)
        };
        let database = {
            let d = self.database.trim().to_string();
            if d.is_empty() { None } else { Some(d) }
        };
        let client = {
            let c = self.client.trim().to_string();
            if c.is_empty() { None } else { Some(c) }
        };
        let project = {
            let p = self.project.trim().to_string();
            if p.is_empty() { None } else { Some(p) }
        };
        let timeout: u64 = self.timeout.trim().parse().unwrap_or(30);
        let username = self.username.trim().to_string();
        let password = self.password.read(cx).value().to_string();

        let mut profile = ConnectionStore::create_sql_login(
            name,
            server,
            port,
            database,
            username,
            password,
            self.encrypt,
            self.trust,
        );
        if let (AuthMode::SqlLogin, Some(account_id)) =
            (self.auth_mode, self.connection_sql_account)
            && let AuthenticationType::SqlLogin { secret_ref, .. } = &mut profile.authentication
        {
            secret_ref.provider = SecretProvider::MacOsKeychain;
            secret_ref.key = account_id.to_string();
        }
        profile.environment = self.environment;
        profile.database_type = self.database_type;
        profile.engine_auto_detect =
            self.engine_auto_detect && self.database_type.is_command_engine();
        profile.client = client;
        profile.project = project;
        profile.timeout_seconds = if timeout == 0 { 30 } else { timeout };
        profile.statement_timeout_seconds = self
            .statement_timeout
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|s| *s > 0);
        profile.startup_sql = {
            let text = self.startup_sql.trim();
            if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            }
        };
        profile.notes = {
            let text = self.notes.trim();
            (!text.is_empty()).then(|| text.to_string())
        };
        profile.block_all_but_select = self.block_select;
        profile.require_approved_changes = self.approved_changes;
        profile.auto_wrap_rollback = self.rollback;

        if crate::engine_form::uses_tls_modes(self.database_type) {
            profile.tls_mode = self.tls_mode;
            // Keep the two legacy booleans in sync so builds that predate
            // `tls_mode` read a safe equivalent of the selected mode.
            let (encrypt, trust) = self.tls_mode.legacy_flags();
            profile.encrypt = encrypt;
            profile.trust_server_certificate = trust;
        }
        let tls_path = |s: &str| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(std::path::PathBuf::from(t))
            }
        };
        profile.tls_ca_file = tls_path(&self.tls_ca_file);
        profile.tls_client_cert_file = tls_path(&self.tls_client_cert_file);
        profile.tls_client_key_file = tls_path(&self.tls_client_key_file);

        match self.auth_mode {
            AuthMode::SqlLogin => {}
            AuthMode::Integrated => profile.authentication = AuthenticationType::Integrated,
            AuthMode::EntraBrowser => profile.authentication = AuthenticationType::EntraBrowser,
            AuthMode::AwsRdsIam => {
                profile.authentication = AuthenticationType::AwsRdsIam {
                    username: self.username.trim().to_string(),
                    region: self.aws_region.trim().to_string(),
                    profile: {
                        let aws_profile = self.aws_profile.trim();
                        if aws_profile.is_empty() {
                            None
                        } else {
                            Some(aws_profile.to_string())
                        }
                    },
                };
                profile.encrypt = true;
            }
            AuthMode::GcpCloudSqlIam => {
                profile.authentication = AuthenticationType::GcpCloudSqlIam {
                    username: self.username.trim().to_string(),
                };
                profile.encrypt = true;
            }
            // An untouched stand-in keeps the saved keyring entry; a typed
            // token is in memory here and the store moves it into the
            // keyring on save exactly like a typed SQL-login password.
            AuthMode::AuthToken => {
                let typed = self.password.read(cx).value().trim().to_string();
                let secret_ref = match self.connection_sql_account {
                    Some(id) if typed == crate::connection_editor::password_mask() => SecretRef {
                        provider: SecretProvider::MacOsKeychain,
                        key: id.to_string(),
                    },
                    _ => SecretRef {
                        provider: SecretProvider::InMemory,
                        key: typed,
                    },
                };
                profile.authentication = AuthenticationType::AuthToken { secret_ref };
            }
            AuthMode::PgOAuth | AuthMode::PgOAuthToken => {
                let typed = self.password.read(cx).value().trim().to_string();
                let secret_ref = match self.connection_sql_account {
                    Some(id) if typed == crate::connection_editor::password_mask() => SecretRef {
                        provider: SecretProvider::MacOsKeychain,
                        key: id.to_string(),
                    },
                    _ => SecretRef {
                        provider: SecretProvider::InMemory,
                        key: typed,
                    },
                };
                profile.authentication =
                    self.pg_oauth_authentication(self.username.trim().to_string(), secret_ref);
                profile.encrypt = true;
            }
            AuthMode::Warehouse => {
                self.warehouse_form
                    .read(cx)
                    .apply(&mut profile, SecretMode::Save)?;
            }
            // `KustoForm::apply` below.
            AuthMode::AzureIdentity => {}
        }

        self.oracle_form.read(cx).apply(&mut profile);

        // Preserve the Entra account binding for Entra auth modes so editing
        // a bound profile here does not silently drop the binding.
        if matches!(self.auth_mode, AuthMode::EntraBrowser) {
            profile.entra_account = self.entra_account.clone();
        }

        if let Some(id) = self.editing_id {
            profile.id.0 = id;
            // This inline form does not expose routing, the confirmation
            // settings, engine type, or provenance/status, so carry the saved
            // values forward rather than silently resetting them on edit (a
            // ViaRelay profile must stay ViaRelay; a profile with
            // "confirm data changes" on must keep confirming). The modal
            // ConnectionEditor owns the full set of controls.
            if let Some(existing) = ConnectionStore::global().get(id) {
                carry_unexposed_fields(&mut profile, &existing);
            }
        } else if let Some(pending) = &self.duplicate_of {
            // A duplicate keeps the copy's own fresh id and the settings this
            // form has no control for — taken from the copy, whose tunnel and
            // proxy secrets already point at re-minted keyring entries, never
            // from the source profile.
            profile.id = pending.copy.profile.id;
            carry_unexposed_fields(&mut profile, &pending.copy.profile);
        }
        apply_pasted_tls_direct(&mut profile, self.pasted_tls_direct);
        // After the carry-over: this form has its own proxy field.
        self.kusto_form
            .read(cx)
            .apply(&mut profile, self.auth_mode, SecretMode::Save)?;
        Ok(profile)
    }

    /// Push the canonical TLS values into the select and path inputs.
    pub(super) fn sync_tls_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let label = crate::connection_editor::tls_mode_label(self.tls_mode).to_string();
        self.tls_mode_select.update(cx, |state, cx| {
            state.set_selected_value(&label, window, cx);
        });
        let values = [
            (self.tls_ca_input.clone(), self.tls_ca_file.clone()),
            (
                self.tls_cert_input.clone(),
                self.tls_client_cert_file.clone(),
            ),
            (self.tls_key_input.clone(), self.tls_client_key_file.clone()),
        ];
        for (input, value) in values {
            let w = &mut *window;
            input.update(cx, move |s, cx| s.set_value(value, w, cx));
        }
    }

    /// Normalizes the form for a Lance location; `keep_write_choice` keeps
    /// the current read-only / writes setting, otherwise it starts read-only.
    fn apply_lance_defaults(
        &mut self,
        keep_write_choice: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.engine_auto_detect = false;
        self.auth_mode = AuthMode::SqlLogin;
        self.username.clear();
        self.connection_sql_account = None;
        self.entra_account = None;
        self.username_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.password
            .update(cx, |state, cx| state.set_value("", window, cx));

        self.database = "main".to_string();
        self.database_dropdown_open = false;
        self.database_list = None;
        self.database_list_error = None;
        self.database_input
            .update(cx, |state, cx| state.set_value("main", window, cx));

        self.encrypt = false;
        self.trust = false;
        self.tls_mode = TlsMode::Disable;
        self.tls_ca_file.clear();
        self.tls_client_cert_file.clear();
        self.tls_client_key_file.clear();
        self.sync_tls_inputs(window, cx);
        if !keep_write_choice {
            self.block_select = true;
        }
        self.rollback = false;
        self.startup_sql.clear();
        self.startup_sql_input
            .update(cx, |state, cx| state.set_value("", window, cx));
    }

    /// The Server, Database, secret and Paste fields' example text for
    /// `engine`, from the same `engine_form` descriptors the connection
    /// editor uses: a Kusto form shows a cluster URI under "Cluster URI",
    /// not `server.example.com`, and its masked field does not say
    /// "password".
    pub(super) fn apply_engine_field_placeholders(
        &mut self,
        engine: DatabaseType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let server = crate::engine_form::server_placeholder(engine);
        self.server_input
            .update(cx, |state, cx| state.set_placeholder(server, window, cx));
        let database = crate::engine_form::database_placeholder(engine);
        self.database_input
            .update(cx, |state, cx| state.set_placeholder(database, window, cx));
        let secret = crate::localization::text(crate::engine_form::secret_placeholder_key(
            engine,
            "connections.management.password_placeholder",
        ));
        self.password
            .update(cx, |state, cx| state.set_placeholder(secret, window, cx));
        let paste = crate::engine_form::paste_placeholder(engine);
        self.url_paste_input
            .update(cx, |state, cx| state.set_placeholder(paste, window, cx));
    }

    /// Switch the form to `engine`: port, TLS and sign-in defaults follow.
    /// An Auto-detect switch onto a managed AWS cache also turns TLS on
    /// (MemoryDB and IAM sign-in need it).
    pub(super) fn apply_engine(
        &mut self,
        engine: DatabaseType,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old = self.database_type;
        self.database_type = engine;
        self.encrypt = crate::engine_form::encrypt_after_engine_change(self.encrypt, engine);
        let port = crate::engine_form::port_after_engine_change(&self.port, old, engine);
        if port != self.port {
            self.port = port.clone();
            self.port_input
                .update(cx, |state, cx| state.set_value(port, window, cx));
        }
        self.apply_engine_field_placeholders(engine, window, cx);
        self.auth_mode = self.auth_mode.after_engine_change(old, engine);
        if self.auth_mode == AuthMode::SqlLogin {
            let placeholder = crate::engine_form::sql_login_user_placeholder(engine);
            self.username_input.update(cx, |state, cx| {
                state.set_placeholder(placeholder, window, cx);
            });
        }
        self.warehouse_form
            .update(cx, |form, cx| form.set_engine(engine, window, cx));
        self.kusto_form
            .update(cx, |form, cx| form.set_engine(engine, cx));
        self.oracle_form
            .update(cx, |form, cx| form.set_engine(engine, window, cx));
        if let Some(server) = crate::engine_form::server_after_engine_change(&self.server, engine) {
            self.server = server.to_string();
            self.server_input
                .update(cx, |state, cx| state.set_value(server, window, cx));
        }
        // Redshift credentials should not start out on a plaintext mode left
        // over from the previous engine.
        if engine == DatabaseType::Redshift && self.tls_mode == TlsMode::Disable {
            self.set_tls_mode(TlsMode::VerifyFull, cx);
            self.sync_tls_inputs(window, cx);
        }
        self.host_validation = if crate::engine_form::is_file_engine(engine) {
            if engine.is_lance() {
                // Lance <-> LanceDB keeps the write choice; arriving from
                // another engine starts read-only.
                self.apply_lance_defaults(old.is_lance(), window, cx);
            }
            HostValidationResult::Valid
        } else {
            crate::connection_editor::validate_server_text(engine, &self.server)
        };
        if self.engine_auto_detect {
            let mode = crate::engine_form::tls_after_auto_detect(self.tls_mode, old, engine);
            if mode != self.tls_mode {
                self.set_tls_mode(mode, cx);
                self.sync_tls_inputs(window, cx);
            }
        }
        self.test_result = None;
        self.mark_dirty();
        cx.notify();
    }

    /// Writes the selected TLS mode and keeps the two legacy booleans in
    /// sync so builds that predate `tls_mode` read a safe equivalent.
    pub(super) fn set_tls_mode(&mut self, mode: TlsMode, cx: &mut Context<Self>) {
        if self.tls_mode != mode {
            self.mark_dirty();
        }
        self.tls_mode = mode;
        let (encrypt, trust) = mode.legacy_flags();
        self.encrypt = encrypt;
        self.trust = trust;
        if self.test_result.is_some() {
            self.test_result = None;
        }
        cx.notify();
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn handle_browse_lance_directory(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = self.form_loads;
        crate::file_prompt::pick(true, None, window, cx, move |this, path, window, cx| {
            if this.form_loads != form {
                return;
            }
            if let Err(error) =
                ConnectionProfile::lance_local(this.name.as_str(), &path, this.database_type)
            {
                this.status_message = error;
                cx.notify();
                return;
            }
            this.status_message.clear();
            crate::sandbox_access::remember(&path);
            this.server = path.to_string_lossy().into_owned();
            this.host_validation = HostValidationResult::Valid;
            let value = this.server.clone();
            this.server_input
                .update(cx, |state, cx| state.set_value(value, window, cx));
            this.test_result = None;
            this.mark_dirty();
            cx.notify();
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn handle_browse_tls_file(
        &mut self,
        field: super::TlsPathField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let form = self.form_loads;
        crate::file_prompt::pick(
            false,
            Some(crate::localization::text(
                "connections.management.select_certificate_title",
            )),
            window,
            cx,
            move |this, path, window, cx| {
                if this.form_loads != form {
                    return;
                }
                crate::sandbox_access::remember(&path);
                let value = path.to_string_lossy().to_string();
                let input = match field {
                    super::TlsPathField::Ca => {
                        this.tls_ca_file = value.clone();
                        &this.tls_ca_input
                    }
                    super::TlsPathField::ClientCert => {
                        this.tls_client_cert_file = value.clone();
                        &this.tls_cert_input
                    }
                    super::TlsPathField::ClientKey => {
                        this.tls_client_key_file = value.clone();
                        &this.tls_key_input
                    }
                };
                input.update(cx, |state, cx| {
                    state.set_value(value, window, cx);
                });
                this.mark_dirty();
                cx.notify();
            },
        );
    }

    pub(super) fn toggle_encrypt(&mut self, checked: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.encrypt = checked;
        self.mark_dirty();
        if self.test_result.is_some() {
            self.test_result = None;
        }
        cx.notify();
    }

    pub(super) fn toggle_trust(&mut self, checked: bool, _: &mut Window, cx: &mut Context<Self>) {
        self.trust = checked;
        self.mark_dirty();
        if self.test_result.is_some() {
            self.test_result = None;
        }
        cx.notify();
    }

    pub(super) fn toggle_block_select(
        &mut self,
        checked: bool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.block_select = checked;
        self.mark_dirty();
        cx.notify();
    }

    pub(super) fn toggle_approved_changes(
        &mut self,
        checked: bool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.approved_changes = checked;
        self.mark_dirty();
        cx.notify();
    }

    pub(super) fn toggle_rollback(
        &mut self,
        checked: bool,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.rollback = checked;
        self.mark_dirty();
        cx.notify();
    }

    /// Point the form at a `tnsnames.ora` alias: it stands in the Server
    /// field on its own, because it already names the service.
    pub(super) fn apply_oracle_alias(
        &mut self,
        alias: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.server = alias.clone();
        self.server_input
            .update(cx, |state, cx| state.set_value(alias, window, cx));
        self.database.clear();
        self.database_input
            .update(cx, |state, cx| state.set_value("", window, cx));
        self.host_validation =
            crate::connection_editor::validate_server_text(self.database_type, &self.server);
    }

    pub(super) fn apply_pasted_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.url_paste_input.read(cx).value().to_string();
        match sqlly_core::parse_connection_url(&raw) {
            Err(error) => {
                let error = crate::localization::message(error.message());
                self.status_message = crate::localization::format(
                    "connections.management.connection_string_read_failed",
                    &[("error", error.as_str())],
                );
            }
            Ok(mut parsed) => {
                if !crate::engine_form::connection_engine_supported(parsed.engine) {
                    self.status_message = crate::localization::format(
                        "connections.management.unsupported_engine",
                        &[("engine_name", parsed.engine.display_name())],
                    );
                    cx.notify();
                    return;
                }
                // This short form has no fields for roles, and filling in the
                // rest without them would show the whole model.
                if parsed.semantic_model.is_some() {
                    self.status_message =
                        crate::localization::text("semantic_model.form.paste_needs_editor");
                    cx.notify();
                    return;
                }
                // A generic `redis://` paste keeps Auto-detect; a flavored
                // scheme (`valkey://`) or any other engine is an explicit choice.
                self.engine_auto_detect &= parsed.engine == DatabaseType::Redis;
                self.database_type = if self.engine_auto_detect {
                    crate::engine_form::auto_detect_engine(&parsed.server, self.database_type)
                } else {
                    parsed.engine
                };
                self.apply_engine_field_placeholders(self.database_type, window, cx);
                let engine_label =
                    crate::engine_form::picker_label(self.database_type, self.engine_auto_detect);
                self.engine_committed.set(engine_label.clone());
                self.engine_select.update(cx, |state, cx| {
                    state.set_selected_value(&engine_label, window, cx)
                });
                self.server = parsed.server.clone();
                self.server_input
                    .update(cx, |s, cx| s.set_value(parsed.server.clone(), window, cx));
                self.port = if crate::engine_form::is_file_engine(parsed.engine) {
                    String::new()
                } else {
                    parsed.port.map(|p| p.to_string()).unwrap_or_else(|| {
                        crate::engine_form::default_port(parsed.engine).to_string()
                    })
                };
                self.port_input
                    .update(cx, |s, cx| s.set_value(self.port.clone(), window, cx));
                self.database = parsed.database.clone().unwrap_or_default();
                self.database_input
                    .update(cx, |s, cx| s.set_value(self.database.clone(), window, cx));
                if let Some(username) = &parsed.username {
                    self.username = username.clone();
                    self.username_input
                        .update(cx, |s, cx| s.set_value(username.clone(), window, cx));
                }
                let (mode, encrypt, trust) = crate::engine_form::tls_after_paste(
                    (self.tls_mode, self.encrypt, self.trust),
                    &parsed,
                );
                if self.tls_mode != mode {
                    self.mark_dirty();
                }
                self.tls_mode = mode;
                self.encrypt = encrypt;
                self.trust = trust;
                if let Some(direct) = parsed.tls_direct {
                    self.pasted_tls_direct = Some((parsed.engine.connection_kind(), direct));
                }
                if let Some(path) = &parsed.tls_ca_file {
                    self.tls_ca_file = path.to_string_lossy().to_string();
                }
                if let Some(path) = &parsed.tls_client_cert_file {
                    self.tls_client_cert_file = path.to_string_lossy().to_string();
                }
                if let Some(path) = &parsed.tls_client_key_file {
                    self.tls_client_key_file = path.to_string_lossy().to_string();
                }
                self.sync_tls_inputs(window, cx);
                if parsed.integrated_security
                    && matches!(
                        parsed.engine,
                        DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
                    )
                {
                    self.set_auth_mode(AuthMode::Integrated, window, cx);
                } else if crate::engine_form::is_warehouse(parsed.engine) {
                    let password = parsed.password.take();
                    self.warehouse_form.update(cx, |form, cx| {
                        form.prefill(
                            parsed.engine,
                            parsed.username.as_deref(),
                            password.as_deref(),
                            parsed.warehouse.as_ref(),
                            parsed.warehouse_auth.as_ref(),
                            window,
                            cx,
                        );
                    });
                    self.set_auth_mode(AuthMode::Warehouse, window, cx);
                } else if crate::engine_form::uses_auth_token(parsed.engine) {
                    self.set_auth_mode(AuthMode::AuthToken, window, cx);
                } else if parsed.engine.is_dax() {
                    // The address decides the sign-in: Entra for Power BI, a name and password for a server.
                    let mode = crate::semantic_model::form::sign_in_for(&self.server)
                        .unwrap_or(AuthMode::SqlLogin);
                    self.set_auth_mode(mode, window, cx);
                } else if parsed.username.is_some()
                    || parsed.password.is_some()
                    || parsed.oracle_options.is_some()
                {
                    self.set_auth_mode(AuthMode::SqlLogin, window, cx);
                }
                self.oracle_form.update(cx, |form, cx| {
                    form.fill(parsed.engine, parsed.oracle_options.as_ref(), window, cx)
                });
                if self.name.trim().is_empty() {
                    self.name = crate::engine_form::derived_connection_name(&parsed);
                    self.name_input
                        .update(cx, |s, cx| s.set_value(self.name.clone(), window, cx));
                }
                if let Some(password) = parsed.password {
                    self.password
                        .update(cx, |f, cx| f.set_value(password, window, cx));
                    self.connection_sql_account = None;
                }
                self.host_validation = if crate::engine_form::is_file_engine(parsed.engine) {
                    if self.server.trim().is_empty() {
                        HostValidationResult::Empty
                    } else {
                        HostValidationResult::Valid
                    }
                } else {
                    crate::connection_editor::validate_server_text(parsed.engine, &self.server)
                };
                self.url_paste_input
                    .update(cx, |s, cx| s.set_value("", window, cx));
                self.url_paste_open = false;
                self.mark_dirty();
                let ignored = parsed.extra_options.len();
                self.status_message = if ignored == 0 {
                    crate::localization::text("connections.management.connection_string_filled")
                } else {
                    crate::localization::format(
                        "connections.management.connection_string_filled_ignored",
                        &[("ignored_count", &ignored.to_string())],
                    )
                };
            }
        }
        cx.notify();
    }

    /// Mark the connection form as edited (enables the discard-on-close
    /// guard) and clear a pending close confirmation.
    pub(super) fn mark_dirty(&mut self) {
        self.dirty = true;
        self.close_confirm = false;
    }

    /// A Test Connection verdict speaks only for the fields it ran with:
    /// editing the server / cluster URI, database or user clears it.
    pub(super) fn clear_test_outcome(&mut self) {
        self.test_result = None;
        self.test_success = false;
    }
}

/// Copy onto `profile` every setting the management form has no control for,
/// so saving from this form never silently resets what the modal editor wrote.
/// Lance profiles keep their constructor defaults for routing, transport, and
/// mutation settings.
/// A local Lance profile for a directory, or a read-only cloud profile for
/// an `s3://` / `az://` / `abfss://` / `gs://` / `db://` location. Cloud
/// settings come from `existing` when its provider still matches, else the
/// provider's default sign-in (ambient credentials, or an API key to enter
/// for managed LanceDB).
pub(super) fn lance_profile_shape(
    name: &str,
    server: &str,
    database_type: sqlly_core::DatabaseType,
    existing: Option<sqlly_core::lance_remote::LanceRemoteConfig>,
) -> Result<ConnectionProfile, String> {
    use sqlly_core::lance_remote::{
        LanceRemoteConfig, is_lance_remote_uri, normalize_lance_remote_uri,
    };
    if !is_lance_remote_uri(server) {
        return ConnectionProfile::lance_local(name, server, database_type);
    }
    let (provider, _) = normalize_lance_remote_uri(server)?;
    let config = existing
        .filter(|config| config.provider == provider)
        .unwrap_or_else(|| LanceRemoteConfig::for_provider(provider));
    ConnectionProfile::lance_remote(name, server, database_type, config)
}

/// Direct or strict TLS from a pasted connection string. Runs after
/// [`carry_unexposed_fields`], which brings the saved setting back.
pub(super) fn apply_pasted_tls_direct(
    profile: &mut ConnectionProfile,
    pasted: Option<(sqlly_core::ConnectionKind, bool)>,
) {
    use sqlly_core::ConnectionKind;
    let kind = profile.database_type.connection_kind();
    let Some((_, direct)) = pasted.filter(|(pasted_for, _)| *pasted_for == kind) else {
        return;
    };
    profile.tls_direct = direct
        && match kind {
            ConnectionKind::PostgresWire => true,
            // TDS 8.0 has no unencrypted form.
            ConnectionKind::Tds => profile.encrypt,
            _ => false,
        };
}

pub(super) fn carry_unexposed_fields(profile: &mut ConnectionProfile, source: &ConnectionProfile) {
    use crate::connection::{ProfileForm, carry_hidden_fields};
    carry_hidden_fields(ProfileForm::Inline, profile, source);
}
