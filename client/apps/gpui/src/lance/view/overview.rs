//! Table overview (spec OBJ, CON-08): rows, size, location, last update,
//! format, fragments and indexes, each with how it was obtained; the remote
//! connection facts; every capability with its reason; and the semantic
//! role overrides other panels use as defaults.

use sqlly_lance::{Capabilities, CapabilityState, DataSize, RowCount};

use crate::preferences::DateFormat;

mod verdict;

use super::roles::{ResolvedRoles, RoleSource, role_candidates};
use super::*;
use crate::lance::view_support::WholePointSize as _;
pub(super) use verdict::HealthAction;
use verdict::{capability_groups, cause_text, health_findings, overview_verdict};

impl LanceTableView {
    pub(super) fn load_overview(&mut self, cx: &mut Context<Self>) {
        let Some((generation, cancellation)) = self.overview_operation.begin() else {
            return;
        };
        self.overview_error = None;
        let table = self.table.clone();
        let version = self.version;
        self.spawn_request(
            generation,
            cancellation,
            move |backend, cancellation| async move {
                backend.overview(&table, version, cancellation).await
            },
            |this, cx, generation, result| this.apply_overview(generation, result, cx),
            cx,
        );
        cx.notify();
    }

    pub(super) fn apply_overview(
        &mut self,
        generation: u64,
        result: BackendResult<OverviewData>,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(mut data) => {
                if !self.overview_operation.succeed(generation) {
                    return;
                }
                // Typed questions embed with each vector column's recorded
                // model; the Embedding models section says which, so the
                // adapter's blanket "model inference: not supported" would
                // only contradict it.
                data.capabilities = without_model_inference(&data.capabilities);
                self.overview_date_format = connection_date_format(&self.profile);
                self.overview = Some(data);
                self.overview_error = None;
                self.search_lab_dirty = true;
            }
            Err(error) => {
                let kind = error.kind;
                if !self.overview_operation.fail(generation, kind) {
                    return;
                }
                self.overview_error = (kind != LanceErrorKind::Cancelled).then_some(error);
            }
        }
        cx.notify();
    }

    pub(super) fn role_subscription(
        role: SemanticRole,
        select: &Entity<SelectState<Vec<String>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            select,
            window,
            move |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_selects {
                    return;
                }
                let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row) else {
                    return;
                };
                let Some(schema) = this.schema_metadata.as_ref() else {
                    return;
                };
                // Row 0 keeps the inferred column; the rest name a column.
                let column = index
                    .checked_sub(1)
                    .and_then(|index| role_candidates(role, schema).get(index).cloned());
                this.set_role_override(role, column, cx);
            },
        )
    }

    pub(super) fn set_role_override(
        &mut self,
        role: SemanticRole,
        column: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if self.role_overrides.get(role) == column.as_deref() {
            return;
        }
        self.role_overrides.set(role, column);
        self.role_save_error = roles::save_semantic_role_overrides(
            self.profile.id.0,
            &self.table,
            &self.role_overrides,
        )
        .err()
        .map(|error| error.to_string());
        self.roles_dirty = true;
        if role == SemanticRole::Id
            && let Some(metadata) = self.schema_metadata.clone()
        {
            self.configure_page(&metadata);
            self.load_data(cx);
        }
        cx.notify();
    }

    /// The table's effective roles, or `None` before the schema loads.
    pub fn resolved_roles(&self) -> Option<ResolvedRoles> {
        self.schema_metadata
            .as_ref()
            .map(|schema| ResolvedRoles::resolve(&self.role_overrides, schema))
    }

    pub(super) fn sync_role_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.roles_dirty {
            return;
        }
        let Some(schema) = self.schema_metadata.clone() else {
            return;
        };
        let resolved = ResolvedRoles::resolve(&self.role_overrides, &schema);
        self.syncing_selects = true;
        for (role, select) in self.role_selects.clone() {
            let candidates = role_candidates(role, &schema);
            let mut items = vec![match resolved.get(role) {
                RoleSource::Inferred(column) => crate::localization::format(
                    "lance.overview.role_use_inferred",
                    &[("column_name", column)],
                ),
                _ => crate::localization::text("lance.overview.role_none"),
            }];
            items.extend(candidates.iter().cloned());
            let selected = match self.role_overrides.get(role) {
                Some(column) => candidates
                    .iter()
                    .position(|candidate| candidate == column)
                    .map(|index| index + 1),
                None => Some(0),
            };
            select.update(cx, |select, cx| {
                select.set_items(items, window, cx);
                select.set_selected_index(selected.map(IndexPath::new), window, cx);
            });
        }
        self.syncing_selects = false;
        self.roles_dirty = false;
    }

    pub(super) fn render_overview(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let body = if let Some(error) = &self.overview_error {
            self.render_metadata_error(error, cx)
        } else if let Some(data) = &self.overview {
            div()
                .id("lance-overview-scroll")
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .gap(px(Theme::scaled(10.0)))
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(8.0)))
                // What this tab can do first, then the few facts most
                // people open the Overview for; the rest folds away.
                .child(self.render_verdict(data, cx))
                .children(self.render_health_advisor(data, cx))
                .child(self.render_capabilities(data, cx))
                .child(super::super::view_support::section_label(
                    "lance.overview.facts_heading",
                ))
                .children(self.render_facts(data, cx))
                .child(super::super::view_support::section_label(
                    "lance.overview.roles_heading",
                ))
                .child(self.render_roles())
                .into_any_element()
        } else {
            self.render_operation(LanceSection::Overview, cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(self.render_inline_operation(LanceSection::Overview, cx))
            .child(body)
            .into_any_element()
    }

    /// What works here as one line, what does not as a second line, and
    /// the reasons (grouped by cause, or every capability with "Show all")
    /// folded under that second line: a read-only tab leads with what it
    /// can do, not with a table of refusals.
    fn render_capabilities(&self, data: &OverviewData, cx: &mut Context<Self>) -> AnyElement {
        let total = data.capabilities.iter().count();
        if total == 0 {
            return super::super::view_support::empty_text("lance.overview.no_capabilities");
        }
        let (available, unavailable) = capability_summary(data);
        let line = |key: &'static str, names: &[String]| {
            div()
                .min_w_0()
                .text_size(px(Theme::font_size_ratio(0.9)))
                .child(crate::localization::format(
                    key,
                    &[("capabilities", &names.join(", "))],
                ))
        };
        let mut column = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(px(Theme::scaled(4.0)))
            .child(super::super::view_support::section_label(
                "lance.overview.capabilities_heading",
            ));
        if !available.is_empty() {
            column = column.child(line("lance.overview.available_line", &available));
        }
        if unavailable.is_empty() {
            return column
                .child(super::super::view_support::note_text(
                    "lance.overview.capabilities_all_supported",
                ))
                .into_any_element();
        }
        let open = self.show_capability_reasons;
        column = column.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    line("lance.overview.unavailable_line", &unavailable)
                        .text_color(Theme::text_dim()),
                )
                .child(super::super::view_support::disclosure_toggle(
                    "lance-overview-capability-reasons",
                    "lance.overview.unavailable_reasons_toggle",
                    open,
                    cx.listener(|this, _, _, cx| {
                        this.show_capability_reasons = !this.show_capability_reasons;
                        cx.notify();
                    }),
                )),
        );
        if !open {
            return column.into_any_element();
        }
        let limited = unavailable.len();
        let label = if self.show_all_capabilities {
            crate::localization::format(
                "lance.overview.capabilities_show_limited",
                &[("count", &crate::localization::count(limited))],
            )
        } else {
            crate::localization::format(
                "lance.overview.capabilities_show_all",
                &[("count", &crate::localization::count(total))],
            )
        };
        let rows = capability_rows(
            data,
            self.show_all_capabilities,
            self.profile.is_lance_remote(),
        );
        column
            .child(capability_table(self.show_all_capabilities, rows))
            .child(
                div().flex().flex_row().child(
                    // A real (bordered) button, not bare text.
                    Button::new("lance-overview-capabilities-toggle")
                        .small_whole()
                        .label(label)
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_all_capabilities(cx))),
                ),
            )
            .into_any_element()
    }

    /// The table's headline facts, then "More details" folding the rest
    /// of them, the connection and the embedding models.
    fn render_facts(&self, data: &OverviewData, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut facts = overview_facts(data, &self.overview_date_format);
        let rest = facts.split_off(PRIMARY_FACTS.min(facts.len()));
        let connection = connection_facts(data);
        let storage = storage_section(&data.overview);
        let embedding = embedding_section(&data.overview.schema);
        let hidden = rest.len()
            + connection.len()
            + storage.len().saturating_sub(1)
            + embedding.len().saturating_sub(1);
        let open = self.show_overview_details;
        let mut out: Vec<AnyElement> = facts.into_iter().map(fact_row).collect();
        out.push(super::super::view_support::disclosure_toggle_text(
            "lance-overview-details",
            crate::localization::format(
                "lance.overview.more_details_toggle",
                &[("count", &crate::localization::count(hidden))],
            ),
            open,
            cx.listener(|this, _, _, cx| {
                this.show_overview_details = !this.show_overview_details;
                cx.notify();
            }),
        ));
        if open {
            out.extend(rest.into_iter().map(fact_row));
            out.extend(storage);
            out.push(super::super::view_support::section_label(
                "lance.overview.connection_heading",
            ));
            out.extend(connection.into_iter().map(fact_row));
            out.extend(embedding);
        }
        out
    }

    /// The sentence the Overview opens with, and "Open connection
    /// settings" when the profile is what keeps writes off.
    fn render_verdict(&self, data: &OverviewData, cx: &mut Context<Self>) -> AnyElement {
        let verdict = overview_verdict(
            &self.access_chip(),
            self.profile.is_lance_remote(),
            &data.capabilities,
        );
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .child(super::super::view_support::verdict_line(
                verdict.text,
                verdict.tone,
            ))
            .children(verdict.offer_settings.then(|| {
                Button::new("lance-overview-open-settings")
                    .small_whole()
                    .label(crate::localization::text(
                        "lance.overview.open_settings_button",
                    ))
                    .on_click(cx.listener(|_, _, _, cx| {
                        cx.emit(LanceTableEvent::WriteOptInRequested);
                    }))
            }))
            .into_any_element()
    }

    /// Actionable fragment, deletion, and index-coverage recommendations,
    /// each with a one-click jump into the Maintenance tab.
    fn render_health_advisor(
        &self,
        data: &OverviewData,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let findings = health_findings(&data.overview, self.indexes.as_ref());
        if findings.is_empty() {
            return None;
        }
        let accent = Theme::warning();
        Some(
            div()
                .id("lance-overview-health-advisor")
                .flex()
                .flex_col()
                .flex_shrink_0()
                .max_w(px(Theme::scaled(1100.0)))
                .gap(px(Theme::scaled(6.0)))
                .px(px(Theme::scaled(10.0)))
                .py(px(Theme::scaled(8.0)))
                .rounded(px(Theme::scaled(6.0)))
                .border_1()
                .border_color(accent.opacity(0.35))
                .bg(accent.opacity(0.08))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(accent)
                        .child(crate::localization::text(
                            "lance.overview.health_advisor_heading",
                        )),
                )
                .children(findings.into_iter().enumerate().map(|(index, finding)| {
                    let action = finding.action.clone();
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(Theme::scaled(8.0)))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_size(px(Theme::font_size_ratio(0.9)))
                                .child(finding.message),
                        )
                        .child(
                            Button::new(("lance-overview-health-action", index))
                                .small_whole()
                                .label(finding.action_label)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_maintenance_for_health(action.clone(), window, cx);
                                })),
                        )
                }))
                .into_any_element(),
        )
    }

    pub(super) fn toggle_all_capabilities(&mut self, cx: &mut Context<Self>) {
        self.show_all_capabilities = !self.show_all_capabilities;
        cx.notify();
    }

    fn render_roles(&self) -> AnyElement {
        let Some(resolved) = self.resolved_roles() else {
            return super::super::view_support::note_text("lance.overview.roles_need_schema");
        };
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(Theme::scaled(12.0)));
        for (role, select) in &self.role_selects {
            let source = match resolved.get(*role) {
                RoleSource::User(_) => crate::localization::text("lance.overview.role_source_user"),
                RoleSource::Inferred(_) => {
                    crate::localization::text("lance.overview.role_source_inferred")
                }
                RoleSource::MissingOverride(column) => crate::localization::format(
                    "lance.overview.role_source_missing",
                    &[("column_name", column)],
                ),
                RoleSource::Unknown => {
                    crate::localization::text("lance.overview.role_source_unknown")
                }
            };
            row = row.child(
                div()
                    .w(px(Theme::scaled(200.0)))
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(2.0)))
                    .child(field(
                        role_label_key(*role),
                        Select::new(select).into_any_element(),
                    ))
                    .child(super::super::view_support::note(source)),
            );
        }
        let error = self.role_save_error.as_ref().map(|error| {
            super::super::view_support::error_text(crate::localization::format(
                "lance.overview.role_save_failed",
                &[("error", error)],
            ))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(row)
            .children(error)
            .into_any_element()
    }
}

fn role_label_key(role: SemanticRole) -> &'static str {
    match role {
        SemanticRole::Id => "lance.overview.role_id",
        SemanticRole::Text => "lance.overview.role_text",
        SemanticRole::Vector => "lance.overview.role_vector",
        SemanticRole::Media => "lance.overview.role_media",
    }
}

/// One labelled fact: the label, the value, and how it was obtained.
pub(super) struct Fact {
    pub label: String,
    pub value: String,
    pub basis: Option<String>,
}

fn fact(label: String, value: String, basis: Option<String>) -> Fact {
    Fact {
        label,
        value,
        basis,
    }
}

/// The capabilities without model inference, which the Overview replaces
/// with the per-column embedding models.
fn without_model_inference(capabilities: &Capabilities) -> Capabilities {
    let Ok(mut value) = serde_json::to_value(capabilities) else {
        return capabilities.clone();
    };
    if let Some(entries) = value
        .get_mut("entries")
        .and_then(serde_json::Value::as_object_mut)
    {
        entries.remove("model_inference");
    }
    serde_json::from_value(value).unwrap_or_else(|_| capabilities.clone())
}

/// One fact per vector column: the model its vectors were recorded with
/// (provider, model, dimensions), with whether typed questions can use it,
/// or that no model is recorded so typed questions are unavailable.
pub(super) fn embedding_model_facts(schema: &sqlly_lance::SchemaMetadata) -> Vec<Fact> {
    use crate::lance::query_input_model::{QuestionBlocker, question_embedder};
    schema
        .vector_candidates
        .iter()
        .filter_map(|candidate| {
            let model =
                crate::lance::retrieval_backend::retrieval_model(schema, &candidate.path).ok()?;
            let label = crate::localization::format(
                "lance.overview.embedding_column_label",
                &[("column", &candidate.path)],
            );
            let dimensions = crate::localization::count(candidate.dimensions);
            if model.provider == "precomputed" {
                return Some(fact(
                    label,
                    crate::localization::format(
                        "lance.overview.embedding_not_recorded",
                        &[("dimensions", &dimensions)],
                    ),
                    None,
                ));
            }
            let basis = match question_embedder(&model, false) {
                Ok(_) => "lance.overview.embedding_questions_ready",
                Err(QuestionBlocker::UnsupportedProvider(_)) => {
                    "lance.overview.embedding_provider_unsupported"
                }
                Err(QuestionBlocker::Inconsistent(_)) => "lance.overview.embedding_inconsistent",
                Err(QuestionBlocker::NoRecordedModel) => "lance.overview.embedding_questions_off",
            };
            Some(fact(
                label,
                crate::localization::format(
                    "lance.overview.embedding_recorded",
                    &[
                        ("provider", &model.provider),
                        ("model", &model.provider_model_id),
                        ("dimensions", &dimensions),
                    ],
                ),
                Some(crate::localization::text(basis)),
            ))
        })
        .collect()
}

/// The "Storage breakdown" heading and its facts; nothing when the backend
/// did not report storage stats (for example, managed remote tables).
fn storage_section(overview: &sqlly_lance::TableOverview) -> Vec<AnyElement> {
    let Some(summary) = overview.storage_summary.as_ref() else {
        return Vec::new();
    };
    let deleted_basis = if summary.physical_rows > 0 && summary.deleted_rows > 0 {
        let pct = (summary.deleted_rows as f64 / summary.physical_rows as f64) * 100.0;
        Some(format!("{pct:.1}%"))
    } else {
        None
    };
    let mut facts = vec![
        fact(
            crate::localization::text("lance.overview.storage_physical_rows_label"),
            crate::localization::count(summary.physical_rows),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.storage_deleted_rows_label"),
            crate::localization::count(summary.deleted_rows),
            deleted_basis,
        ),
        fact(
            crate::localization::text("lance.overview.storage_data_files_label"),
            crate::localization::count(summary.data_file_count),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.storage_deletion_files_label"),
            crate::localization::count(summary.deletion_file_count),
            None,
        ),
    ];
    if !summary.columns.is_empty() {
        let top_columns: Vec<String> = summary
            .columns
            .iter()
            .take(5)
            .map(|col| {
                let size = crate::lance::view_support::bytes(col.bytes_on_disk);
                let share = format!("{:.1}", col.share_pct);
                crate::localization::format(
                    "lance.overview.storage_column_entry",
                    &[("column", &col.column), ("size", &size), ("share", &share)],
                )
            })
            .collect();
        facts.push(fact(
            crate::localization::text("lance.overview.storage_top_columns_label"),
            top_columns.join(" · "),
            None,
        ));
    }
    std::iter::once(super::super::view_support::section_label(
        "lance.overview.storage_heading",
    ))
    .chain(facts.into_iter().map(fact_row))
    .collect()
}

/// The "Embedding models" heading and its facts; nothing for a table
/// without vector columns.
fn embedding_section(schema: &sqlly_lance::SchemaMetadata) -> Vec<AnyElement> {
    let facts = embedding_model_facts(schema);
    if facts.is_empty() {
        return Vec::new();
    }
    std::iter::once(super::super::view_support::section_label(
        "lance.overview.embedding_heading",
    ))
    .chain(facts.into_iter().map(fact_row))
    .collect()
}

fn not_available() -> String {
    crate::localization::text("lance.overview.not_available")
}

/// The app's Date format with the connection's own display zone applied,
/// as the result grids from this connection use it.
pub(super) fn connection_date_format(profile: &ConnectionProfile) -> DateFormat {
    let mut prefs = crate::preferences::ResultFormattingPreferences::load();
    crate::result_cell_format::apply_connection_display_zone(
        &mut prefs,
        profile.display_time_zone.as_ref(),
    );
    prefs.defaults.date_format
}

/// An instant in `format`'s pattern and zone, with the zone named
/// ("2026-12-04 13:10:22 UTC", "… Europe/Berlin", "… UTC+01:00" for local
/// time). "As stored" has no zone to convert to, so it keeps RFC 3339,
/// which carries its own offset.
pub(super) fn instant_text(time: chrono::DateTime<chrono::Utc>, format: &DateFormat) -> String {
    use crate::result_cell_format::{ResolvedZone, render_in_zone, resolve_zone};
    // Whole seconds: the format keeps any fraction the value carries, and
    // a manifest's microseconds are noise in an overview.
    let time = chrono::Timelike::with_nanosecond(&time, 0).unwrap_or(time);
    let Some(text) =
        crate::result_cell_format::format_datetime_text_in_zone(&time.to_rfc3339(), format, None)
    else {
        return time.to_rfc3339();
    };
    // An unknown zone name renders in UTC, so it is named UTC too.
    let zone = match resolve_zone(format.time_zone_mode.clone(), &format.time_zone_identifier)
        .unwrap_or(ResolvedZone::Utc)
    {
        ResolvedZone::Utc | ResolvedZone::AsStored => "UTC".to_string(),
        ResolvedZone::Named(tz) => tz.name().to_string(),
        ResolvedZone::Local => render_in_zone(time, &ResolvedZone::Local, "UTC%:z"),
    };
    format!("{text} {zone}")
}

pub(super) fn overview_facts(data: &OverviewData, date_format: &DateFormat) -> Vec<Fact> {
    let overview = &data.overview;
    let rows = match &overview.rows {
        RowCount::Exact(count) => fact(
            crate::localization::text("lance.overview.rows_label"),
            crate::localization::count(count),
            Some(crate::localization::text("lance.overview.rows_exact_basis")),
        ),
        RowCount::Unknown { reason } => fact(
            crate::localization::text("lance.overview.rows_label"),
            crate::localization::text("lance.overview.unknown_value"),
            Some(reason.clone()),
        ),
    };
    let size = match &overview.data_size {
        DataSize::CurrentVersionDataFiles(bytes) => fact(
            crate::localization::text("lance.overview.size_label"),
            format!(
                "{} ({} B)",
                crate::lance::view_support::bytes(*bytes),
                crate::localization::count(bytes)
            ),
            Some(crate::localization::text("lance.overview.size_basis")),
        ),
        DataSize::Unknown { reason } => fact(
            crate::localization::text("lance.overview.size_label"),
            crate::localization::text("lance.overview.unknown_value"),
            Some(reason.clone()),
        ),
    };
    let backend = match overview.backend {
        sqlly_lance::BackendKind::RawLance => {
            crate::localization::text("lance.overview.backend_raw")
        }
        sqlly_lance::BackendKind::EmbeddedLanceDb => {
            crate::localization::text("lance.overview.backend_embedded")
        }
    };
    vec![
        rows,
        size,
        fact(
            crate::localization::text("lance.overview.version_label"),
            overview.resolved_version.to_string(),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.last_updated_label"),
            overview
                .last_updated
                .map_or_else(not_available, |time| instant_text(time, date_format)),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.location_label"),
            overview.storage_location.clone(),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.format_label"),
            overview
                .format_version
                .clone()
                .unwrap_or_else(not_available),
            Some(crate::localization::text("lance.overview.format_basis")),
        ),
        fact(
            crate::localization::text("lance.overview.fragments_label"),
            overview
                .fragment_count
                .map_or_else(not_available, crate::localization::count),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.indexes_label"),
            overview
                .index_count
                .map_or_else(not_available, crate::localization::count),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.columns_label"),
            crate::localization::count(overview.schema.arrow_schema.fields().len()),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.backend_label"),
            backend,
            None,
        ),
        fact(
            crate::localization::text("lance.overview.sdk_label"),
            sdk_text(&data.capabilities.sdk),
            None,
        ),
    ]
}

fn sdk_text(sdk: &sqlly_lance::SdkVersions) -> String {
    let mut parts = vec![
        format!("Lance {}", sdk.lance),
        format!("DataFusion {}", sdk.datafusion),
        format!("Arrow {}", sdk.arrow),
    ];
    if let Some(lancedb) = &sdk.lancedb {
        parts.insert(1, format!("LanceDB {lancedb}"));
    }
    parts.join(" · ")
}

pub(super) fn connection_facts(data: &OverviewData) -> Vec<Fact> {
    let Some(remote) = &data.remote else {
        return vec![fact(
            crate::localization::text("lance.overview.connection_label"),
            crate::localization::text("lance.overview.local_connection"),
            None,
        )];
    };
    let verification = match &remote.verification {
        sqlly_lance::remote::RemoteVerification::Verified => fact(
            crate::localization::text("lance.overview.verification_label"),
            crate::localization::text("lance.overview.verified"),
            None,
        ),
        sqlly_lance::remote::RemoteVerification::Preview { reason } => fact(
            crate::localization::text("lance.overview.verification_label"),
            crate::localization::text("lance.overview.preview"),
            Some(reason.clone()),
        ),
    };
    vec![
        fact(
            crate::localization::text("lance.overview.remote_location_label"),
            remote.location.uri().to_string(),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.region_label"),
            remote.region.clone().unwrap_or_else(not_available),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.endpoint_label"),
            remote.endpoint.clone().unwrap_or_else(not_available),
            None,
        ),
        fact(
            crate::localization::text("lance.overview.principal_label"),
            remote.principal.to_string(),
            None,
        ),
        verification,
    ]
}

fn fact_row(fact: Fact) -> AnyElement {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(Theme::scaled(8.0)))
        .text_size(px(Theme::font_size_ratio(0.9)))
        .child(
            div()
                .w(px(Theme::scaled(150.0)))
                .text_color(Theme::text_dim())
                .child(fact.label),
        )
        .child(div().min_w_0().child(fact.value))
        .children(fact.basis.map(|basis| {
            div()
                .min_w_0()
                .text_color(Theme::text_dim())
                .text_size(px(Theme::font_size_ratio(0.8)))
                .child(basis)
        }))
        .into_any_element()
}

pub(super) fn capability_state_text(state: CapabilityState) -> String {
    crate::localization::text(match state {
        CapabilityState::Supported => "lance.overview.capability_supported",
        CapabilityState::Unsupported => "lance.overview.capability_unsupported",
        CapabilityState::Unknown => "lance.overview.capability_unknown",
        CapabilityState::PermissionDenied => "lance.overview.capability_permission_denied",
        CapabilityState::ServerManaged => "lance.overview.capability_server_managed",
    })
}

/// The capability's readable name, sentence-cased for a grid cell (the
/// catalog names are lowercase because the connection test summary inlines
/// them in a sentence).
pub(super) fn capability_name(kind: sqlly_lance::CapabilityKind) -> String {
    let name = crate::connection_management::lance_cloud_summary::capability_label(kind);
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => name,
    }
}

/// How many of [`overview_facts`] the Overview shows before "More
/// details": rows, data size, version and last update.
pub(super) const PRIMARY_FACTS: usize = 4;

/// The names of the capabilities that work here and of the ones that do
/// not (refused, unsupported, managed by the server or unverified), each
/// in the catalog's order.
pub(super) fn capability_summary(data: &OverviewData) -> (Vec<String>, Vec<String>) {
    let mut available = Vec::new();
    let mut unavailable = Vec::new();
    for (kind, capability) in data.capabilities.iter() {
        if capability.state == CapabilityState::Supported {
            available.push(capability_name(*kind));
        } else {
            unavailable.push(capability_name(*kind));
        }
    }
    (available, unavailable)
}

/// One line of the Capabilities table: grouped by cause (default), the
/// state, the cause and the capabilities it covers; with `show_all`, one
/// capability, its state and its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CapabilityRow {
    pub cells: [String; 3],
}

/// Every capability with its state and reason (`show_all`), or by default
/// only the refusals, one row per cause listing the capabilities it covers.
/// Reasons are the catalog's sentences for each kind and state, never the
/// engine's English.
pub(super) fn capability_rows(
    data: &OverviewData,
    show_all: bool,
    cloud: bool,
) -> Vec<CapabilityRow> {
    if !show_all {
        return capability_groups(&data.capabilities, cloud)
            .into_iter()
            .map(|group| CapabilityRow {
                cells: [
                    capability_state_text(group.state),
                    group.cause,
                    group
                        .capabilities
                        .into_iter()
                        .map(capability_name)
                        .collect::<Vec<_>>()
                        .join(", "),
                ],
            })
            .collect();
    }
    data.capabilities
        .iter()
        .map(|(kind, capability)| CapabilityRow {
            cells: [
                capability_name(*kind),
                capability_state_text(capability.state),
                // A supported capability needs no reason: leave it blank.
                if capability.state == CapabilityState::Supported {
                    String::new()
                } else {
                    cause_text(*kind, capability.state, cloud)
                },
            ],
        })
        .collect()
}

/// The Capabilities rows as a table in the body font: the reasons are
/// sentences, so they wrap instead of being cut off in a monospace grid.
fn capability_table(show_all: bool, rows: Vec<CapabilityRow>) -> AnyElement {
    let headers = if show_all {
        [
            crate::localization::text("lance.overview.capability_column"),
            crate::localization::text("lance.overview.capability_state_column"),
            crate::localization::text("lance.overview.capability_reason_column"),
        ]
    } else {
        [
            crate::localization::text("lance.overview.capability_state_column"),
            crate::localization::text("lance.overview.cause_column"),
            crate::localization::text("lance.overview.affected_capabilities_column"),
        ]
    };
    // Grouped: State | Why (widest) | Capabilities. All: Capability |
    // State | Reason (widest).
    let widths: [Option<f32>; 3] = if show_all {
        [Some(200.0), Some(150.0), None]
    } else {
        [Some(150.0), None, Some(280.0)]
    };
    let line = |cells: [AnyElement; 3], header: bool| {
        let mut row = div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(4.0)))
            .border_b_1()
            .border_color(Theme::border());
        if header {
            row = row
                .text_color(Theme::text_dim())
                .font_weight(gpui::FontWeight::SEMIBOLD);
        }
        for (cell, width) in cells.into_iter().zip(widths) {
            let cell_box = div().min_w_0().child(cell);
            row = row.child(match width {
                Some(width) => cell_box.w(px(Theme::scaled(width))).flex_shrink_0(),
                None => cell_box.flex_1(),
            });
        }
        row.into_any_element()
    };
    let header = line(headers.map(|header| header.into_any_element()), true);
    div()
        .flex()
        .flex_col()
        .max_w(px(Theme::scaled(1100.0)))
        .text_size(px(Theme::font_size_ratio(0.9)))
        .child(header)
        .children(
            rows.into_iter()
                .map(|row| line(row.cells.map(|cell| cell.into_any_element()), false)),
        )
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::preferences::DateTimeZoneMode;

    #[test]
    fn last_updated_uses_the_date_pattern_and_names_the_zone() {
        let time = chrono::DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let utc = DateFormat::default();
        assert_eq!(instant_text(time, &utc), "2023-11-14 22:13:20 UTC");
        let fractional = chrono::DateTime::from_timestamp(1_700_000_000, 123_456_000).unwrap();
        assert_eq!(
            instant_text(fractional, &utc),
            "2023-11-14 22:13:20 UTC",
            "no microseconds"
        );
        let tokyo = DateFormat {
            time_zone_mode: DateTimeZoneMode::AlwaysInTimeZone,
            time_zone_identifier: "Asia/Tokyo".into(),
            ..DateFormat::default()
        };
        assert_eq!(instant_text(time, &tokyo), "2023-11-15 07:13:20 Asia/Tokyo");
        let as_stored = DateFormat {
            time_zone_mode: DateTimeZoneMode::NativeAsStored,
            ..DateFormat::default()
        };
        assert_eq!(instant_text(time, &as_stored), time.to_rfc3339());
    }

    #[test]
    fn overview_drops_model_inference_and_reports_the_recorded_model_per_column() {
        let capabilities: Capabilities = serde_json::from_value(serde_json::json!({
            "backend": "embedded_lance_db",
            "sdk": {"arrow": "a", "datafusion": "d", "lance": "l", "lancedb": "ldb"},
            "entries": {
                "sql_select": {"state": "supported", "reason": null},
                "model_inference": {"state": "unsupported", "reason": "only precomputed raw vectors are accepted"}
            }
        }))
        .unwrap();
        let shown = without_model_inference(&capabilities);
        assert!(
            shown
                .get(sqlly_lance::CapabilityKind::ModelInference)
                .is_none()
        );
        assert!(shown.get(sqlly_lance::CapabilityKind::SqlSelect).is_some());

        let mut schema = crate::lance::backend::fake::schema_metadata();
        assert!(
            !schema.vector_candidates.is_empty(),
            "fixture has a vector column"
        );
        let not_recorded = embedding_model_facts(&schema);
        assert_eq!(not_recorded.len(), schema.vector_candidates.len());
        let dimensions = crate::localization::count(schema.vector_candidates[0].dimensions);
        assert_eq!(
            not_recorded[0].value,
            crate::localization::format(
                "lance.overview.embedding_not_recorded",
                &[("dimensions", &dimensions)],
            )
        );
        assert!(not_recorded[0].basis.is_none());

        let metadata = &mut schema.vector_candidates[0].metadata;
        metadata.insert(
            "embedding.provider".into(),
            "ollama:nomic-embed-text".into(),
        );
        metadata.insert("embedding.model".into(), "nomic-embed-text".into());
        let recorded = embedding_model_facts(&schema);
        assert!(
            recorded[0].value.contains("ollama:nomic-embed-text"),
            "{}",
            recorded[0].value
        );
        assert!(recorded[0].value.contains("nomic-embed-text"));
        assert!(recorded[0].value.contains(&dimensions));
        assert_eq!(
            recorded[0].basis.as_deref(),
            Some(crate::localization::text("lance.overview.embedding_questions_ready").as_str())
        );
    }

    #[test]
    fn only_capabilities_that_are_not_supported_count_as_limited() {
        let data = crate::lance::backend::fake::overview_data();
        let (available, unavailable) = capability_summary(&data);
        assert_eq!(unavailable.len(), 1);
        assert_eq!(
            available.len() + unavailable.len(),
            data.capabilities.iter().count()
        );
    }

    #[test]
    fn the_headline_facts_are_rows_size_version_and_last_update() {
        let data = crate::lance::backend::fake::overview_data();
        let facts = overview_facts(&data, &DateFormat::default());
        let labels: Vec<String> = facts[..PRIMARY_FACTS]
            .iter()
            .map(|fact| fact.label.clone())
            .collect();
        assert_eq!(
            labels,
            [
                "lance.overview.rows_label",
                "lance.overview.size_label",
                "lance.overview.version_label",
                "lance.overview.last_updated_label",
            ]
            .map(crate::localization::text)
        );
    }
}
