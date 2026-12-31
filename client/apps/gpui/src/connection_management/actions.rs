use super::*;

/// Copy every keyring secret a duplicate re-minted from its source entry to
/// the copy's own. Returns how many could not be copied (nothing stored
/// under the source, or the keyring refused); the copy's references to those
/// stay dangling until the user re-enters the secret.
pub(super) fn copy_duplicate_secrets(secrets: &[sqlly_core::SecretCopy]) -> usize {
    let mut failures = 0;
    for copy in secrets {
        let (Ok(from), Ok(to)) = (
            Uuid::parse_str(&copy.from.key),
            Uuid::parse_str(&copy.to.key),
        ) else {
            failures += 1;
            continue;
        };
        match crate::sql_credentials::copy_password(from, to) {
            Ok(true) => {}
            Ok(false) | Err(_) => failures += 1,
        }
    }
    failures
}

/// Status-line wording for secrets a duplicate could not take over.
pub(super) fn secrets_not_copied_warning(failures: usize) -> Option<String> {
    match failures {
        0 => None,
        1 => Some(crate::localization::text(
            "connections.management.secret_copy_warning_one",
        )),
        count => Some(crate::localization::format(
            "connections.management.secret_copy_warning_many",
            &[("count", &count.to_string())],
        )),
    }
}

impl ConnectionManagement {
    pub(super) fn handle_save(
        &mut self,
        _: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_profile(cx);
    }

    /// Whether the connection was edited elsewhere since this form was
    /// filled. Says so once; doing it again goes ahead.
    fn edited_elsewhere(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(id) = self.editing_id else {
            return false;
        };
        let edit = ConnectionStore::global().edit_count(id);
        if std::mem::replace(&mut self.editing_edit, edit) == edit {
            return false;
        }
        self.status_message = crate::localization::text("connections.management.edited_elsewhere");
        cx.notify();
        true
    }

    /// Commit the form to the connection store. Returns `false` (leaving the
    /// form untouched) when validation fails, so callers that want to close
    /// afterwards can keep the dialog open instead.
    pub(super) fn save_profile(&mut self, cx: &mut Context<Self>) -> bool {
        if crate::connection::connections_are_proxied() {
            self.status_message =
                crate::localization::text("connections.management.proxy_save_read_only");
            cx.notify();
            return false;
        }
        if self
            .editing_id
            .is_some_and(crate::connection::connection_is_provisioned)
        {
            self.status_message =
                crate::localization::text("connections.management.provisioned_save_read_only");
            cx.notify();
            return false;
        }
        if !self.build_form(cx).can_save() {
            self.status_message =
                crate::localization::text("connections.management.fix_validation_before_save");
            cx.notify();
            return false;
        }
        if self.editing_id.is_none()
            && let Some(limit) = crate::license::saved_connection_limit_now()
            && !crate::license::fits_saved_connection_limit(
                Some(limit),
                ConnectionStore::global().list().len(),
                1,
            )
        {
            self.status_message = crate::license::connection_limit_reason(limit);
            cx.emit(ConnectionManagementEvent::UnlockRequested);
            cx.notify();
            return false;
        }
        let mut profile = match self.build_profile(cx) {
            Ok(profile) => profile,
            Err(error) => {
                self.status_message = error;
                cx.notify();
                return false;
            }
        };
        if self.edited_elsewhere(cx) {
            return false;
        }
        let written_secret_id = match self.persist_auth_secret(&mut profile) {
            Ok(id) => id,
            Err(error) => {
                self.status_message = error;
                cx.notify();
                return false;
            }
        };
        let previous_cloud = match self.store_lance_secrets(&profile, cx) {
            Ok(previous) => previous,
            Err(error) => {
                self.status_message = error;
                cx.notify();
                return false;
            }
        };
        let secret_warning = self.commit_profile(&profile, written_secret_id);
        self.finish_lance_save(previous_cloud, &profile, cx);
        self.refresh_tree(cx);
        self.dirty = false;
        self.close_confirm = false;
        self.status_message = match secret_warning {
            Some(warning) => crate::localization::format(
                "connections.management.saved_with_secret_warning",
                &[("profile_name", &profile.name), ("warning", &warning)],
            ),
            None => crate::localization::format(
                "connections.management.saved_profile",
                &[("profile_name", &profile.name)],
            ),
        };
        cx.emit(ConnectionManagementEvent::Saved(profile));
        true
    }

    /// Move a newly-typed in-memory auth secret (SQL Login password, libSQL
    /// auth token, or PostgreSQL OAuth client secret / bearer token) into the
    /// OS keyring so `connections.json` never stores a plaintext secret.
    /// Returns the keyring id that was written (if any), so a pending
    /// duplicate does not overwrite it with the source profile's old secret.
    fn persist_auth_secret(
        &mut self,
        profile: &mut ConnectionProfile,
    ) -> Result<Option<Uuid>, String> {
        let sql_login_username = match &profile.authentication {
            AuthenticationType::SqlLogin { username, .. } => Some(username.clone()),
            _ => None,
        };
        let Some(secret_ref) = profile.authentication.secret_ref_mut() else {
            return Ok(None);
        };
        if secret_ref.provider != SecretProvider::InMemory || secret_ref.key.is_empty() {
            return Ok(None);
        }
        let store = ConnectionStore::global();
        let account_id = self
            .connection_sql_account
            .unwrap_or_else(|| store.preferred_auth_secret_id(profile.id.0));
        crate::sql_credentials::store_password(account_id, &secret_ref.key)?;
        secret_ref.provider = SecretProvider::MacOsKeychain;
        secret_ref.key = account_id.to_string();
        self.connection_sql_account = Some(account_id);
        if let Some(username) = sql_login_username {
            store.upsert_sql_auth_account(SqlAuthAccount {
                id: account_id,
                name: profile.name.clone(),
                username,
            });
        }
        Ok(Some(account_id))
    }

    /// Write the form's profile to the store: update in place when editing
    /// (cleaning up any keyring secrets no longer referenced by it or any
    /// other profile), insert beside the source when the form holds a
    /// duplicate (copying only the source's keyring secrets that the copy
    /// still references), append otherwise. Leaves the form editing the saved
    /// profile. Returns a warning when a duplicate's secret could not be
    /// copied.
    fn commit_profile(
        &mut self,
        profile: &ConnectionProfile,
        written_secret_id: Option<Uuid>,
    ) -> Option<String> {
        let store = ConnectionStore::global();
        let mut profile = profile.clone();
        let source = self.duplicate_of.as_ref().map(|pending| pending.source);
        if let Some(id) = self.editing_id.or(source) {
            let (client, project) = &self.opened_groups;
            store.keep_groups(&mut profile, (Some(client), Some(project)), id);
        }
        let profile = &profile;
        if let Some(id) = self.editing_id {
            let previous = store.get(id);
            store.update(id, profile.clone());
            self.editing_edit = store.edit_count(id);
            if let Some(previous) = previous {
                store.cleanup_orphaned_secrets(&previous, Some(profile));
            }
            return None;
        }
        let warning = match self.duplicate_of.take() {
            Some(pending) => {
                // Cloud Lance and warehouse secrets are typed again, not
                // copied.
                let failures = if profile.database_type.is_lance()
                    || crate::engine_form::is_warehouse(profile.database_type)
                {
                    0
                } else {
                    let kept = crate::connection::profile_keychain_secret_ids(profile);
                    let to_copy: Vec<_> = pending
                        .copy
                        .secrets
                        .iter()
                        .filter(|copy| {
                            Uuid::parse_str(&copy.to.key).ok().is_some_and(|to_id| {
                                kept.contains(&to_id) && Some(to_id) != written_secret_id
                            })
                        })
                        .cloned()
                        .collect();
                    copy_duplicate_secrets(&to_copy)
                };
                store.add_after(pending.source, profile.clone());
                self.selected = Some(format!("profile:{}", profile.id.0));
                secrets_not_copied_warning(failures)
            }
            None => {
                store.add(profile.clone());
                None
            }
        };
        self.editing_id = Some(profile.id.0);
        self.editing_edit = store.edit_count(profile.id.0);
        warning
    }

    /// Load an independent copy of the selected saved connection into the
    /// form as a new, unsaved profile: `"<name> (copy)"`, every setting
    /// carried over, its own fresh keyring references. The original's SQL
    /// password is verified readable up front; when it is not, the copy starts
    /// with an empty password field and the status line says so. Nothing is
    /// written until Save.
    pub(super) fn handle_duplicate(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if crate::connection::connections_are_proxied() {
            self.status_message =
                crate::localization::text("connections.management.proxy_duplicate_read_only");
            cx.notify();
            return;
        }
        let Some(id) = self.editing_id else {
            self.status_message =
                crate::localization::text("connections.management.select_connection_to_duplicate");
            cx.notify();
            return;
        };
        let store = ConnectionStore::global();
        let Some(original) = store.get(id) else {
            self.status_message =
                crate::localization::text("connections.management.connection_not_found");
            cx.notify();
            return;
        };
        let taken: Vec<String> = store.list().into_iter().map(|p| p.name).collect();
        let mut copy =
            original.duplicate_named(sqlly_core::unique_copy_name(&original.name, taken));
        self.load_profile(copy.profile.clone(), window, cx);
        // Cloud Lance secrets are never copied: the sign-in section asks
        // for them again and says why.
        if copy.profile.is_lance_remote() {
            self.lance_cloud
                .update(cx, |form, cx| form.mark_duplicate(cx));
        }
        if crate::engine_form::is_warehouse(copy.profile.database_type) {
            self.warehouse_form
                .update(cx, |form, cx| form.mark_duplicate(window, cx));
            self.connection_sql_account = None;
        }
        self.kusto_form
            .update(cx, |form, cx| form.mark_duplicate(cx));
        if self.auth_mode == AuthMode::AzureIdentity {
            self.connection_sql_account = None;
        }
        self.editing_id = None;
        self.selected = None;

        // The SQL password rides on the account reference this form shows as
        // a masked field. Confirm the original's entry can be read now, so a
        // copy that would save without one says so instead of failing later;
        // the form then holds a plain password field for the user to fill,
        // and the unreadable pair is dropped so Save does not retry it.
        let mut password_missing = false;
        if let Some(fresh) = self.connection_sql_account {
            let fresh_key = fresh.to_string();
            let source = copy
                .secrets
                .iter()
                .find(|s| s.to.key == fresh_key)
                .and_then(|s| Uuid::parse_str(&s.from.key).ok());
            if let Some(source) = source
                && !matches!(crate::sql_credentials::load_password(source), Ok(Some(_)))
            {
                password_missing = true;
                self.connection_sql_account = None;
                self.password
                    .update(cx, |f, cx| f.set_value("", window, cx));
                copy.secrets.retain(|s| s.to.key != fresh_key);
            }
        }
        self.duplicate_of = Some(PendingDuplicate { source: id, copy });
        self.mark_dirty();
        self.status_message = if password_missing {
            crate::localization::format(
                "connections.management.duplicate_password_missing",
                &[("profile_name", &original.name)],
            )
        } else {
            crate::localization::format(
                "connections.management.duplicate_created",
                &[("profile_name", &original.name)],
            )
        };
        cx.notify();
    }

    pub(super) fn handle_connect(
        &mut self,
        _: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.build_form(cx).can_save() {
            self.status_message =
                crate::localization::text("connections.management.fix_validation_before_connect");
            cx.notify();
            return;
        }
        let mut profile = match self.build_profile(cx) {
            Ok(profile) => profile,
            Err(error) => {
                self.status_message = error;
                cx.notify();
                return;
            }
        };
        if self.edited_elsewhere(cx) {
            return;
        }
        let read_only = crate::connection::connections_are_proxied()
            || self
                .editing_id
                .is_some_and(crate::connection::connection_is_provisioned);
        let written_secret_id = if read_only {
            None
        } else {
            match self.persist_auth_secret(&mut profile) {
                Ok(id) => id,
                Err(error) => {
                    self.status_message = error;
                    cx.notify();
                    return;
                }
            }
        };
        let previous_cloud = match self.store_lance_secrets(&profile, cx) {
            Ok(previous) => previous,
            Err(error) => {
                self.status_message = error;
                cx.notify();
                return;
            }
        };
        if let Some(warning) = self.commit_profile(&profile, written_secret_id) {
            self.status_message = warning;
        }
        self.finish_lance_save(previous_cloud, &profile, cx);
        self.refresh_tree(cx);
        self.dirty = false;
        self.close_confirm = false;
        cx.emit(ConnectionManagementEvent::ConnectRequested(profile));
    }

    /// Test every saved connection, one at a time, on demand only. Entra
    /// sign-in and cloud IAM profiles are skipped — they need a minted token,
    /// not a stored password — and so are warehouses, where a test can start
    /// billed compute. Each outcome persists through the same
    /// status records a single test writes, so the health badges update as the
    /// pass walks the list.
    pub(super) fn handle_test_all(
        &mut self,
        _: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use sqlly_core::AuthenticationType;
        if self.testing_all {
            return;
        }
        let all = ConnectionStore::global().list();
        let total_saved = all.len();
        let profiles: Vec<_> = all
            .into_iter()
            .filter(|profile| {
                !matches!(
                    profile.authentication,
                    AuthenticationType::EntraBrowser
                        | AuthenticationType::EntraDeviceCode
                        | AuthenticationType::AwsRdsIam { .. }
                        | AuthenticationType::GcpCloudSqlIam { .. }
                ) && !crate::engine_form::is_warehouse(profile.database_type)
            })
            .collect();
        let skipped = total_saved - profiles.len();
        if profiles.is_empty() {
            self.status_message =
                crate::localization::text("connections.management.no_testable_connections");
            cx.notify();
            return;
        }
        self.testing_all = true;
        self.status_message = crate::localization::format(
            "connections.management.testing_all_progress",
            &[("count", &profiles.len().to_string())],
        );
        cx.notify();
        let router = self.router.clone();
        let log = self.log.clone();
        let async_cx = cx.to_async();
        let weak = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            let mut passed = 0usize;
            let mut failed = 0usize;
            for profile in profiles {
                let id = profile.id.0;
                let label = profile.name.clone();
                let outcome = match crate::sql_credentials::hydrate_profile(profile) {
                    Ok(profile) => {
                        let services = router.services_for(&profile);
                        services.connections.test_connection(&profile).await
                    }
                    // Keyed: resolved on the UI thread (and persisted with
                    // its key), never on this runtime.
                    Err(error) => Err(sqlly_core::StudioError::ConnectionMessage(error)),
                };
                match outcome {
                    Ok(()) => {
                        passed += 1;
                        ConnectionStore::global().record_test_success(id, chrono::Utc::now());
                        log.log_verbose(
                            "connection_test",
                            &format!("Test All: \"{label}\" succeeded"),
                        );
                    }
                    Err(error) => {
                        failed += 1;
                        ConnectionStore::global().record_failure_message(
                            id,
                            chrono::Utc::now(),
                            &error.message(),
                        );
                        log.log_error(
                            "connection_test",
                            &format!("Test All: \"{label}\" failed: {error}"),
                        );
                    }
                }
                // Repaint the tree so badges update as the pass advances.
                let mut cx = async_cx.clone();
                let _ = weak.update(&mut cx, |this, cx| {
                    this.refresh_tree(cx);
                    cx.notify();
                });
            }
            let mut cx = async_cx.clone();
            weak.update(&mut cx, |this, cx| {
                this.testing_all = false;
                this.status_message = if skipped > 0 {
                    crate::localization::format(
                        "connections.management.test_all_summary_skipped",
                        &[
                            ("passed", &passed.to_string()),
                            ("failed", &failed.to_string()),
                            ("skipped", &skipped.to_string()),
                        ],
                    )
                } else {
                    crate::localization::format(
                        "connections.management.test_all_summary",
                        &[
                            ("passed", &passed.to_string()),
                            ("failed", &failed.to_string()),
                        ],
                    )
                };
                this.refresh_tree(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Before a cloud Lance or warehouse profile is stored: check the files a
    /// Lance profile names and write the typed secrets to the system
    /// keychain, so the profile only ever holds references. Returns the settings it replaces (for keychain
    /// cleanup); `Err` leaves the form open with the reason.
    fn store_lance_secrets(
        &mut self,
        profile: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) -> Result<Option<sqlly_core::lance_remote::LanceRemoteConfig>, String> {
        let previous = self
            .editing_id
            .and_then(|id| ConnectionStore::global().get(id))
            .and_then(|saved| saved.lance_remote);
        self.warehouse_form.read(cx).persist_secret()?;
        self.kusto_form.read(cx).persist_secrets(self.auth_mode)?;
        if !profile.is_lance_remote() {
            return Ok(previous);
        }
        let cloud = self.lance_cloud.read(cx);
        if let Some(issue) = cloud.issues(true).into_iter().next() {
            return Err(issue);
        }
        cloud.persist_secrets()?;
        Ok(previous)
    }

    /// After a cloud Lance profile was stored: drop keychain entries it no
    /// longer references (including all entries when switching cloud → local)
    /// and blank the secret fields.
    fn finish_lance_save(
        &mut self,
        previous: Option<sqlly_core::lance_remote::LanceRemoteConfig>,
        profile: &ConnectionProfile,
        cx: &mut Context<Self>,
    ) {
        self.warehouse_form
            .update(cx, |form, cx| form.finish_save(cx));
        let auth_mode = self.auth_mode;
        self.kusto_form
            .update(cx, |form, cx| form.finish_save(auth_mode, cx));
        if previous.is_some() || profile.lance_remote.is_some() {
            self.lance_cloud.update(cx, |form, cx| {
                form.finish_save(previous.as_ref(), profile.lance_remote.as_ref(), cx)
            });
        }
    }

    /// Test a cloud Lance location: the sign-in section opens it read-only
    /// with a Cancel button and reports identity and capabilities. Typed
    /// secrets ride in memory on the test profile; nothing is saved.
    #[cfg(not(target_arch = "wasm32"))]
    fn test_lance_cloud(&mut self, cx: &mut Context<Self>) {
        let issues = self.lance_cloud.read(cx).issues(true);
        let profile = match issues.into_iter().next() {
            Some(issue) => Err(issue),
            None => self.build_lance_profile(super::lance_cloud_model::SecretMode::Test, cx),
        };
        match profile {
            Ok(profile) => {
                self.test_result = None;
                self.status_message.clear();
                self.lance_cloud
                    .update(cx, |form, cx| form.start_test(profile, cx));
            }
            Err(error) => {
                self.status_message = error;
                self.test_result = Some(self.status_message.clone());
                self.test_success = false;
            }
        }
        cx.notify();
    }

    /// Toggle the selected saved connection's favorite star. Pickers list
    /// favorites first.
    pub(super) fn handle_toggle_favorite(
        &mut self,
        _: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(id) = self.editing_id else {
            self.status_message =
                crate::localization::text("connections.management.select_connection_to_favorite");
            cx.notify();
            return;
        };
        let store = ConnectionStore::global();
        let Some(profile) = store.get(id) else {
            self.status_message =
                crate::localization::text("connections.management.save_connection_first");
            cx.notify();
            return;
        };
        let favorite = !profile.favorite;
        store.set_favorite(id, favorite);
        self.status_message = if favorite {
            crate::localization::format(
                "connections.management.favorite_added",
                &[("profile_name", &profile.name)],
            )
        } else {
            crate::localization::format(
                "connections.management.favorite_removed",
                &[("profile_name", &profile.name)],
            )
        };
        self.refresh_tree(cx);
        cx.notify();
    }

    pub(super) fn handle_test(
        &mut self,
        _: &MouseDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.build_form(cx).can_save() {
            self.status_message =
                crate::localization::text("connections.management.fix_validation_before_test");
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if self.database_type.is_lance() && self.lance_cloud.read(cx).is_active() {
            self.test_lance_cloud(cx);
            return;
        }
        // A test must use the warehouse secret typed now, which only a save
        // puts in the credential store.
        let built = self.build_profile(cx).and_then(|mut profile| {
            self.warehouse_form
                .read(cx)
                .apply(&mut profile, super::lance_cloud_model::SecretMode::Test)?;
            self.kusto_form.read(cx).apply(
                &mut profile,
                self.auth_mode,
                super::lance_cloud_model::SecretMode::Test,
            )?;
            Ok(profile)
        });
        let profile = match built {
            Ok(profile) => profile,
            Err(error) => {
                self.status_message = error;
                self.test_result = Some(self.status_message.clone());
                self.test_success = false;
                cx.notify();
                return;
            }
        };
        let profile = match crate::sql_credentials::hydrate_profile(profile) {
            Ok(profile) => profile,
            Err(error) => {
                self.status_message = crate::localization::format(
                    "connections.management.test_password_load_failed",
                    &[("error", &crate::localization::message(error))],
                );
                self.test_result = Some(self.status_message.clone());
                self.test_success = false;
                cx.notify();
                return;
            }
        };
        self.testing = true;
        self.test_result = None;
        self.test_success = false;
        self.status_message =
            crate::localization::text("connections.management.testing_connection");
        cx.notify();

        // Test over the route the profile carries (the form preserves a saved
        // ViaRelay route), matching the modal editor's `handle_test`.
        let services = self.router.services_for(&profile);
        let log = self.log.clone();
        let provider = self.entra_sql_token_provider.clone();
        let profile_label = profile.name.clone();
        let profile_id = profile.id.0;
        let async_cx = cx.to_async();
        let weak = cx.weak_entity();
        cx.spawn(async move |_this, _cx| {
            log.log_verbose(
                "connection_test",
                &format!("Testing connection \"{profile_label}\""),
            );
            // Re-mint the Entra SQL token before dialing so Test Connection
            // refreshes like a query window instead of using a stale token.
            let profile = match &provider {
                Some(provider) => {
                    match crate::azure_sql_token::hydrate_entra_token(provider, profile).await {
                        Ok(profile) => profile,
                        Err(message) => {
                            ConnectionStore::global().record_failure(
                                profile_id,
                                chrono::Utc::now(),
                                &message,
                            );
                            let mut cx = async_cx.clone();
                            weak.update(&mut cx, |this, cx| {
                                this.testing = false;
                                this.test_success = false;
                                this.test_result = Some(crate::localization::format(
                                    "connections.management.connection_failed",
                                    &[("error", &message)],
                                ));
                                this.status_message = message;
                                this.refresh_tree(cx);
                                cx.notify();
                            })
                            .ok();
                            return;
                        }
                    }
                }
                None => profile,
            };
            // PostgreSQL OAuth (browser sign-in): reuse or refresh the stored
            // token, or show the device code while the user approves it.
            #[cfg(not(target_arch = "wasm32"))]
            let profile = if profile.authentication.is_pg_oauth_device_flow() {
                let (challenge_tx, challenge_rx) = tokio::sync::oneshot::channel();
                let on_challenge: Box<dyn FnOnce(crate::pg_oauth_token::DeviceChallenge) + Send> =
                    Box::new(move |challenge| {
                        let _ = crate::browser_open::open_in_browser(&challenge.browser_url);
                        let _ = challenge_tx.send(challenge);
                    });
                let show = weak.clone();
                async_cx
                    .spawn(async move |cx: &mut gpui::AsyncApp| {
                        let Ok(challenge) = challenge_rx.await else {
                            return;
                        };
                        let _ = show.update(cx, |this, cx| {
                            this.status_message = crate::localization::format(
                                "connections.management.pg_oauth_enter_code",
                                &[
                                    ("code", &challenge.user_code),
                                    ("url", &challenge.verification_uri),
                                ],
                            );
                            cx.notify();
                        });
                    })
                    .detach();
                match crate::pg_oauth_token::ensure_token(
                    profile.clone(),
                    Some(on_challenge),
                    tokio_util::sync::CancellationToken::new(),
                )
                .await
                {
                    Ok(token) => {
                        let mut profile = profile;
                        profile.runtime_cloud_iam_token = Some(token);
                        profile
                    }
                    Err(message) => {
                        let message = crate::localization::message(message);
                        ConnectionStore::global().record_failure(
                            profile_id,
                            chrono::Utc::now(),
                            &message,
                        );
                        let mut cx = async_cx.clone();
                        weak.update(&mut cx, |this, cx| {
                            this.testing = false;
                            this.test_success = false;
                            this.test_result = Some(crate::localization::format(
                                "connections.management.connection_failed",
                                &[("error", &message)],
                            ));
                            this.status_message = message;
                            this.refresh_tree(cx);
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                }
            } else {
                profile
            };
            #[cfg(not(target_arch = "wasm32"))]
            let profile = if crate::warehouse_sign_in::applies(&profile) {
                match crate::warehouse_sign_in::ensure(profile).await {
                    Ok(profile) => profile,
                    Err(message) => {
                        let message = crate::localization::message(message);
                        ConnectionStore::global().record_failure(
                            profile_id,
                            chrono::Utc::now(),
                            &message,
                        );
                        let mut cx = async_cx.clone();
                        weak.update(&mut cx, |this, cx| {
                            this.testing = false;
                            this.test_success = false;
                            this.test_result = Some(crate::localization::format(
                                "connections.management.connection_failed",
                                &[("error", &message)],
                            ));
                            this.status_message = message;
                            this.refresh_tree(cx);
                            cx.notify();
                        })
                        .ok();
                        return;
                    }
                }
            } else {
                profile
            };
            let result = services.connections.test_connection(&profile).await;
            match &result {
                Ok(()) => log.log_verbose(
                    "connection_test",
                    &format!("Connection test succeeded for \"{profile_label}\""),
                ),
                Err(e) => log.log_error(
                    "connection_test",
                    &format!("Connection test failed for \"{profile_label}\": {e}"),
                ),
            }
            let mut cx = async_cx.clone();
            weak.update(&mut cx, |this, cx| {
                this.testing = false;
                match result {
                    Ok(()) => {
                        ConnectionStore::global()
                            .record_test_success(profile_id, chrono::Utc::now());
                        this.test_success = true;
                        this.test_result = Some(crate::localization::text(
                            "connections.management.connection_successful",
                        ));
                        this.status_message =
                            crate::localization::text("connections.management.test_succeeded");
                    }
                    Err(e) => {
                        ConnectionStore::global().record_failure_message(
                            profile_id,
                            chrono::Utc::now(),
                            &e.message(),
                        );
                        this.test_success = false;
                        let error = crate::localization::message(e.message());
                        this.test_result = Some(crate::localization::format(
                            "connections.management.connection_failed",
                            &[("error", error.as_str())],
                        ));
                        this.status_message =
                            crate::localization::text("connections.management.test_failed");
                    }
                }
                this.refresh_tree(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn handle_delete(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if crate::connection::connections_are_proxied() {
            self.status_message =
                crate::localization::text("connections.management.proxy_delete_read_only");
            cx.notify();
            return;
        }
        // An unsaved duplicate has no `editing_id`, so the minus button is
        // disabled for it and its source can never be deleted from here.
        let Some(id) = self.editing_id else {
            self.status_message =
                crate::localization::text("connections.management.select_connection_to_delete");
            cx.notify();
            return;
        };
        if crate::connection::connection_is_provisioned(id) {
            self.status_message =
                crate::localization::text("connections.management.provisioned_delete_read_only");
            cx.notify();
            return;
        }
        let store = ConnectionStore::global();
        let name = store.remove_with_secrets(id).map(|p| p.name);
        self.refresh_tree(cx);
        self.add_server(window, cx);
        if let Some(n) = name {
            self.status_message = crate::localization::format(
                "connections.management.deleted_profile",
                &[("profile_name", &n)],
            );
        }
        cx.emit(ConnectionManagementEvent::Deleted(id));
    }

    /// Turn the dialog footer into the unsaved-changes prompt: Save commits
    /// and closes, Discard closes and throws the edits away, Keep editing
    /// (also Escape) returns to the form. The prompt replaces the old
    /// "click Close again to discard" second-chance, which was easy to
    /// trigger accidentally and never offered to save.
    pub(super) fn unsaved_prompt(dialog: Dialog<Self>, cx: &mut Context<Self>) -> Dialog<Self> {
        let entity = cx.entity();
        dialog
            .leading_button(
                div()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::text())
                    .child(crate::localization::text(
                        "connections.management.unsaved_changes_prompt",
                    ))
                    .into_any_element(),
            )
            .button(
                Button::new("cm-discard-changes")
                    .label(crate::localization::text(
                        "connections.management.discard_button",
                    ))
                    .danger()
                    .on_click(move |_: &gpui::ClickEvent, window, app| {
                        entity.update(app, |this, cx| this.discard_and_close(window, cx));
                    })
                    .into_any_element(),
            )
            .confirm(
                crate::localization::text("connections.management.save_unsaved_button"),
                crate::localization::text("connections.management.keep_editing_button"),
            )
            .on_confirm(|this, window, cx| this.save_and_close(window, cx))
            .on_reject(|this, _window, cx| this.cancel_close(cx))
    }

    /// Escape with no popup open: answers an open unsaved-changes prompt
    /// with Keep editing, and otherwise closes through [`Self::request_close`]
    /// (which prompts first when there are unsaved edits). An open popup
    /// keeps the key, so Escape closes the popup and only the popup.
    pub(super) fn handle_close_action(
        &mut self,
        _: &CloseConnectionManagement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if crate::app::escape_belongs_to_open_popup(cx) {
            cx.propagate();
            return;
        }
        if self.close_confirm {
            self.cancel_close(cx);
        } else {
            self.request_close(window, cx);
        }
    }

    /// Single close path: the chrome's ✕, the pane's Close button and Escape
    /// all funnel here. (Scrim clicks do not close this dialog at all — see
    /// the `easy_close(false)` note where the chrome is built.)
    ///
    /// With unsaved edits this does not close: it raises the Save / Discard /
    /// Keep-editing prompt in the footer and waits for an answer.
    pub(super) fn request_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty && !self.close_confirm {
            self.close_confirm = true;
            self.status_message =
                crate::localization::text("connections.management.unsaved_changes_status");
            cx.notify();
            return;
        }
        self.finish_close(window, cx);
    }

    /// Answer the unsaved-changes prompt with Save. A failed validation keeps
    /// the dialog (and the prompt) up rather than closing over a bad form.
    pub(super) fn save_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.save_profile(cx) {
            self.finish_close(window, cx);
        }
    }

    /// Answer the unsaved-changes prompt with Discard: throw the edits away
    /// and close.
    pub(super) fn discard_and_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.dirty = false;
        self.finish_close(window, cx);
    }

    /// Answer the unsaved-changes prompt with Keep editing (also Escape).
    pub(super) fn cancel_close(&mut self, cx: &mut Context<Self>) {
        self.close_confirm = false;
        self.status_message =
            crate::localization::text("connections.management.keep_editing_status");
        cx.notify();
    }

    /// Actually go away. Popped out, the window IS the dialog, so closing
    /// means closing the window; inline, the host clears its overlay slot.
    fn finish_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.close_confirm = false;
        if self.windowed {
            window.remove_window();
        } else {
            cx.emit(ConnectionManagementEvent::Cancelled);
        }
    }

    /// Move the dialog into its own OS window, keeping this same entity (and
    /// therefore every in-progress edit) alive.
    pub(super) fn pop_out(&mut self, cx: &mut Context<Self>) {
        let entity = cx.entity();
        // Opening the window renders this dialog into it immediately, which
        // must not happen inside its own update — defer past it.
        cx.defer(move |cx| {
            let build_entity = entity.clone();
            let opened = crate::dialog::open_detached(
                crate::dialog::DetachedOptions::localized(
                    "connections.management.detached_window_title",
                    Theme::scaled(DIALOG_WIDTH),
                    Theme::scaled(DIALOG_HEIGHT),
                ),
                None,
                cx,
                move |_, cx| {
                    build_entity.update(cx, |dialog, _| dialog.windowed = true);
                    build_entity
                },
            );
            if opened.is_some() {
                // The window owns the dialog now; drop the inline card.
                entity.update(cx, |_, cx| {
                    cx.emit(ConnectionManagementEvent::PoppedOut);
                });
            }
        });
    }

    pub(super) fn handle_close(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.request_close(window, cx);
    }

    pub(super) fn handle_add_server(
        &mut self,
        _: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.add_server(window, cx);
    }

    /// Switch to the Accounts pane (the connection editor's "Add account").
    pub fn show_accounts_pane(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_pane(WorkspacePane::Accounts, window, cx);
        cx.notify();
    }

    pub(super) fn set_pane(
        &mut self,
        pane: WorkspacePane,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pane == pane {
            return;
        }
        self.pane = pane;
        self.database_dropdown_open = false;
        if pane == WorkspacePane::Connections {
            // Entities may have been renamed / added while another pane was
            // active — refresh the client / project select items.
            self.sync_entity_selects(window, cx);
        }
        if pane == WorkspacePane::Accounts {
            self.reload_entra_accounts();
            self.reload_sql_accounts();
            if self.entra_selected.is_none() && self.sql_selected.is_none() {
                if !self.entra_accounts.is_empty() {
                    self.entra_selected = Some(0);
                } else if let Some(account) = self.sql_accounts.first().cloned() {
                    self.sql_selected = Some(account.id);
                    self.sql_account_name = account.name.clone();
                    self.sql_account_username = account.username.clone();
                    self.sql_account_name_input
                        .update(cx, |s, cx| s.set_value(account.name, window, cx));
                    self.sql_account_username_input
                        .update(cx, |s, cx| s.set_value(account.username, window, cx));
                }
            }
        }
        if let Some(kind) = pane.entity_kind() {
            // Select the first entity of the kind so the editor is populated.
            self.entity_status = String::new();
            let first = Self::entity_rows(kind).first().map(|row| row.id);
            match first {
                Some(id) => self.select_entity(kind, id, window, cx),
                None => self.clear_entity_form(window, cx),
            }
        }
        cx.notify();
    }

    // ----- Entra accounts (Accounts pane + auth binding picker) -----
}
